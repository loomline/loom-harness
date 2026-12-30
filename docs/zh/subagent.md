# `loom-harness` 子代理架构

[English](../subagent.md) | 中文

> 配套设计记录：[2026-12-23-subagent-system.md](../../.agents/notes/implemented/architecture/2026-12-23-subagent-system.md) 与 [2026-12-24-subagent-and-multi-agent-collaboration.md](../../.agents/notes/implemented/architecture/2026-12-24-subagent-and-multi-agent-collaboration.md)
>
> 状态：**已实现（Implemented）**。`loom-core` 提供 `ErrorKind::QuotaExhausted` 与轮次边界 `ModelSwitchSlot`。`loom-providers` 将 HTTP 402 与显式配额/额度错误归类为 `ErrorKind::QuotaExhausted`（优先级高于 `Retry-After`）。`loom-subagent` 提供 Markdown + YAML `SubagentDefinition`、带 `agents.json` 清单与依赖 confinement 的发现、单调用户禁用、`ChildContextManifest`、`ScopedHandleReader`、`ChildDerivationOptions::tool_rewriter`（保持 `loom-subagent` 对 `loom-resources` 零依赖）、统一 6,000 字符返回预算、延迟工具纪律、释放许可的前台嵌套（`max_depth = 10`、`max_concurrent = 4`）、统一生命周期状态（`Running`、`Idle`、`Paused { reason: QuotaExhausted }`、`Failed`、`TimedOut`、`Interrupted`、`Killed`）与 `ChildPhase`、`StopMode::{Kill, Interrupt}`、`before_spawn`/`before_resume` 门控 hook、带能力支配/同树约束/仅直接父从错误或中断态恢复的统一 `send_message`（取代 `respond_to_coordinator`）、`NarrowedChildApprovalGuard`、清理 hook、可复用委派工具与语言无关 `WorkflowExecutor` trait。`loom-collab` 提供按作用域隔离的 JSONL `BoardStore`、提及解析、已读游标、审批门控、基于 `BlobStore` 的版本化里程碑产物索引与 `HandoffDescriptor`。`loom-ext-host` 提供惰性零 OS 线程 `LazyTimerService`。`loom-script` 提供瞬态 `LuaWorkflowRunner`（`parallel()`/`pipeline()`）与惰性工作流发现。`loom-protocol`/`loom-app-server`/`loom-app-client`/`loom-acp`/`loom-tui` 提供单所有者交互子会话、`SubsessionDescriptor`、`Killed` 写门控、能力门控的协作板/产物 RPC、审批冒泡、子会话标签页/侧面板/审批角标、统一 `@` 原子、`/agents` 与协作板/产物视图。`loom-coding-agent` 提供内置定义（`general-purpose`、`research`、`self`）、子代理独立 `SkillLoadCache`（含 `resume_child` 重置）、worktree 限制内技能重发现（含 `self`）、fail-closed `dependencies.skills` 预加载与白名单收窄、worktree 生命周期解耦与防冲突回并、默认 `scripting` feature，以及默认启用、可单独禁用的内嵌包（`loom-goal`、`loom-boost`、`loom-swarm`、`loom-teamwork`）。
>
> 横切契约、冲突裁决与交付阶段由[系统优化计划](system-optimization-plan.md)统筹。委派组合了[上下文工程架构](context-engineering.md)（§7）、[执行上下文架构](execution-context.md)（§10）、[会话持久化与恢复架构](session-persistence.md)、[审批与权限架构](approval.md)（§7）、[Hooks 架构](hooks.md)（§4）、[中间件架构](middleware.md)（§8.3）与[工具、技能与 MCP 架构](tools-skills-mcp.md)（§6.2）；那些文档拥有通用机制，本文拥有委派专属契约。

父 Agent 委派工作只有一个原因：让自己的上下文保持干净、连贯。探索、读日志、大范围搜索与验证产生的中间 Token 远多于结论，而这些 Token 都在争夺父 Agent 的注意力预算。子代理把这些噪声转化为有界、结构化的报告。

只有当**两个方向都有显式契约**时，委派才能做到这一点。如果子代理隐式分叉父转录，它就会复制过期计划、噪声与未完成的推理；如果返回是无界自由文本，父 Agent 入站时又把污染付回去；如果工具和权限不从父的有效上限派生，委派对就成了提权路径；如果生命周期绑定在一次 `await` 上，后台工作就无法跨轮存活、被 steer 或被恢复。

本文定义 `loom-harness` 的子代理架构：全新的隔离子会话；能力只减不增的定义；输入用显式任务 manifest，输出用结构化信封；所有上限都收窄的执行派生；可注入的 launcher/runner/spawner 接缝；以及由 `loom-subagent` 拥有生命周期、预算、通知与 hook 的运行时，使任何次级宿主都能在没有 `loom-coding-agent` 的情况下启用、替换或禁用委派。

---

## 1. 为什么委派需要显式契约

看一个具体 trace。父 Agent 被要求审计一个大仓库中的内存泄漏。它的窗口已经装着用户请求、计划和若干文件读取。它把“找出所有分配点里缺少对应释放的位置，并给出证据最充分的三个嫌疑”委派给子代理。

- **隐式分叉**：子代理从父的完整转录开始，带着相同的计划文本、过期的读取片段与父的指令层级。它花 Token 重读自己并未选择的上下文，可能和父的当前计划冲突，它的转录还会污染缓存与可调试性。
- **自由文本返回**：子代理返回 50 KB 的 grep 输出和 200 KB 的 diff。父的上下文比委派前更糟，一次上下文压缩还可能悄悄丢掉子代理真正找到的那一行根因。
- **继承环境权限**：子代理可以写文件、访问父的 blob 句柄、打开交互提示——尽管它本来只是只读调查。
- **没有生命周期契约**：第二次 `send_message` 要么与运行中的子代理竞争，要么从头重启它，要么悄悄丢弃消息。

每个失败都是缺少边界，而不是缺少功能。下面的设计为每一处各配一个契约：输入用 **`ChildContextManifest`**，权限与执行派生用 **`ChildExecutionSpec`**，输出用 **`ChildReturnEnvelope`**，生命周期用**运行时**（派生、steer、停止、恢复与通知）。

业界实践指向同一结论。Anthropic 报告多 Agent 系统的 Token 消耗约为聊天的 15 倍（仅子代理约 4 倍），而子代理的价值来自在独立上下文窗口中并行探索，并返回约 1,000–2,000 Token 的摘要。Codex 把子代理当作拥有独立 rollout、工具注册表与邮箱的完整线程，而不是轻量调用。LangChain Deep Agents 显式提供 `isolated` 与 `fork` 两种模式；Claude Code 明确说明 fresh 子代理无法读取父的 prompt cache，而 fork 共享完全一致的父前缀，且子代理报告会按不可信输出扫描。它们一致同意 `loom-harness` 显式化的两条轴：默认 fresh 隔离，以及收窄的交接边界。

---

## 2. 核心模型：带显式交接的 Fresh 子会话

### 2.1 子代理是完整会话，不是函数调用

子代理是独立会话，拥有自己的会话 id、转录、存储、工具注册表、hook/中间件栈、取消令牌与 provider 预算血缘。它不是嵌套工具调用，也不是父的隐式克隆。harness 提供两个接缝：

- **`ChildSessionLauncher`** 创建并中止子会话（`spawn_child(spec) -> ChildSessionHandle`，以及启动竞态回滚用的 `abort_child(id)`）。
- **`ChildAgentRunner`** 执行并 steer 子代理（`run_child`、`resume_child`、`steer_child`、`finalize_child`），由 `SubagentRuntime` 拥有公共运行状态机；`TaskSpawner` 提供与执行器无关的后台执行。

这一拆分让次级宿主可以在进程内、隔离 OS 进程或远程 worker 中运行子代理，而不改变任何策略或上下文契约。`loom-subagent` 拥有契约与运行时；参考编码 Agent 用 worktree 提供进程内实现。

### 2.2 只保留 Fresh，配合显式授权

`ChildSessionMode::Fresh` 是唯一的会话模式。子代理从不继承父转录的隐式分叉、动态 `S3` 计划/目标提醒或环境句柄。子代理该知道的一切都在 `ChildContextManifest` 里；它能读的一切都是显式授予的。

为什么不加 `Fork` 模式？fork 会把噪声、过期计划与仅属于父的指令复制给子代理，让子代理的有效上下文取决于隐式历史而非可审计的 manifest；而且只有当系统提示、工具 schema 与历史逐字节相同时才能共享父的 prompt cache——只要定义选了不同模型、提示或工具集，这个前提就不成立。真正有用的父上下文通过 `context_refs` 句柄传递；子代理只读调用方选择分享的内容。

fresh 隔离的代价是真实的：fresh 子代理不能复用父的缓存前缀，需要为首次请求付费。第 10 节说明稳定的定义与把任务数据放进用户消息如何恢复兄弟与续跑子代理的缓存复用，以及为什么显式边界值得这一代价。

### 2.3 两个规格：任务数据与执行权限

委派有两个独立规格，对应[执行上下文架构 §10](execution-context.md#10-子-agent-派生与隔离)：

| 规格 | 拥有 | 构造者 | 消费者 |
| :--- | :--- | :--- | :--- |
| `ChildContextManifest` | 任务简报、授予的句柄、约束、完成标准、返回契约、上下文/返回预算 | 调用方（父工具或宿主） | 子提示渲染、句柄策略、返回裁剪 |
| `ChildExecutionSpec` | 身份、血缘、状态、服务、策略、工具、取消、期限、共享预算、工作区根 | 宿主派生策略（`loom-subagent`） | 会话创建、子 Agent 装配、权限与服务门控 |

manifest 是**模型/任务数据**；执行规格是**权限与执行派生**。调用方可以通过 manifest 添加 context refs 或收紧预算，但永远不能借此授予自己服务、放宽权限上限、提高深度上限或读取未授予的句柄。反过来，宿主策略不能通过派生执行状态悄悄放宽 manifest 的上下文预算；它只能在 manifest 基础上收窄。

### 2.4 身份与血缘

子代理真实的 `session_id` 在所有地方都具权威：工具执行、hook、中间件、扩展调用、作业记录、provider header、事件、通知与持久化条目。把执行中的会话 id 重写成 root 的独立 `child_event_scope` **不属于**目标设计；根关联通过血缘字段表达。

每个子代理都记录的血缘字段：

- `child_session_id`：新分配，永不复用。
- `parent_session_id`：直接父会话的真实 id。
- `depth`：根为 0，直接子代理为 1。
- 可选 `agent_path`：人为可读的分层名称，例如
  `/root/audit-memory/scan-allocations`，在同一父的兄弟间唯一，由子规格上的可选名称派生，校验为小写字母、数字、下划线与斜杠。路径用于展示、路由与审计；会话 id 仍是稳定主键。

`ParentChildRecord` 提升为 Schema v2 的一等类型化记录领域（通过原子 `Commit` 信封就地清晰修订，取代临时性的 `Custom("subagent")` 条目；见[会话持久化与恢复架构](session-persistence.md)），并与 launcher 会话元数据并存，使宿主无需把运行保留在内存中就能列出子代理、找到父、重启后重建子代理。

---

## 3. 定义、发现与角色

### 3.1 `SubagentDefinition`（Markdown + YAML frontmatter）

定义是对委派子代理或主 Agent profile 的静态、可复用描述。文件采用 Markdown（系统提示正文）+ YAML frontmatter。名称必须匹配小写 `[a-z0-9-]{3,50}`。未知 frontmatter 字段带诊断忽略；已知字段非法时仅对该定义 fail closed，不阻塞会话。

| 字段 | 类型 | 含义 |
| :--- | :--- | :--- |
| `name` | 必填字符串 | 小写 `[a-z0-9-]{3,50}` 标识 |
| `description` | 可选字符串 | 简洁描述，展示在 `delegate` 与 `loom agents list` |
| `prompt` | 可选字符串 | 追加在基础系统提示之后的 Markdown 正文（`excludeDefaultComponents = true` 时作为唯一正文） |
| `model` | 可选不透明字符串 | 宿主解析 `provider/model` 或裸模型 id |
| `thoughtLevel`（`thought_level`） | 可选字符串 | 针对目标模型的推理能力校验 |
| `tools` | 可选白名单 | 精确工具名或按原始 `(server_name, remote_name)` 元数据匹配的 `mcp__<server>__<tool>`；`None` 继承 |
| `disallowedTools`（`disallowed_tools`） | 列表 | 先于 `tools` 匹配移除；重叠时拒绝优先 |
| `readOnly`（`read_only`） | bool | 按 `read_only_hint` 过滤；未开启 `trust_annotations` 的 MCP 工具被排除 |
| `permissionMode`（`permission_mode`） | 可选 | 仅收窄；宿主与父级有效快照取交集 |
| `maxTurns`（`max_turns`） | 可选 | 本地上限（`>= 1`）；执行规格取最小值 |
| `timeoutMs`（`timeout_ms`） | 可选 | 单次运行期限毫秒数（`0` 禁用超时；默认 `1_800_000`） |
| `background` | 可选 bool | 委派调用省略该项时的首选后台模式 |
| `injectContextFiles`（`inject_context_files`） | 可选 bool | 编码 Agent 别名：`injectAgentsMd`。为 `false` 时跳过 `AGENTS.md` 注入 |
| `mcpServers`（`mcp_servers`） | 映射 | 每 Agent 的 MCP 服务器配置或对父启动快照的引用；项目条目需 `trust_project` 并通过 `loom_mcp::validate_project_override` |
| `returnBudget`（`return_budget`） | 可选 usize | 仅收窄的返回字符上限（`>= 1`，默认 `6000`） |
| `enabled` | bool | 默认 `true`；用户层 `enabled = false` 单调生效 |
| `color` | 可选字符串 | 前端语义主题 token |
| `excludeDefaultComponents`（`exclude_default_components`） | bool | 省略默认宿主提示样板（`role`/`guidelines`/`workspace`/`skills`/`tool_search`）并抑制 `ContextPromptHook` 样板重注入；绝不关闭安全底线 |
| `mainAgent`（`main_agent`） | bool | 可作为根会话 profile 选择 |
| `subagent` | bool | 可通过委派选择（默认 `true`） |
| `dependencies` | 对象 | `skills`（名称或受限相对/`//` 路径；fail-closed、`!resume` 24,000 B/48,000 B 预加载，非空时同时收窄 S0 与 `SkillTool` 白名单）、`agents`（名称或受限相对/`//` 路径）、`rules`（注入子提示的纯文本片段）、`plugins` 与 `hooks`（仅限已安装包/扩展 ID） |

### 3.2 来源、`agents.json`、覆写与内置定义

优先级（高覆盖低）：
`PersonalCustomization` > `Workspace`（近祖先胜过远祖先）> `Global` > `Plugin` > `BuiltIn`。

- 在 `loom-coding-agent` 中，工作区发现扫描 `.agents/agents/<name>.md` 与 `.agents/agents/<name>/agent.md`，并向上沿祖先目录走到检测到的 `.git` 仓库根（止于仓库根）。全局定义位于 `<config_dir>/agents/`。工作区定义需要 `trust_project`。
- 发现目录内的 `agents.json` 清单支持 `entries`、`inherits`、`exclude`、`include_only`（不支持通配符），以及面向 `personal_customization_dir` 的安全 `{user}` 展开。
- 用户偏好（`enabled`、`model`、`thoughtLevel`、`background`）配置在 `[subagents.<name>]`。用户层 `enabled = false` 单调生效，项目层覆写或 `agents.json` 无法重新启用。
- `loom-coding-agent` 的内置定义为 **`general-purpose`**、**`research`**（`read_only = true`、`inject_context_files = false`）与 **`self`**（克隆直接父的收窄提示/模型/思考/工具并去除 `ToolScope::Main` 与宿主排除项，保持 `Fresh` 转录）。不存在隐式 `default` 定义；`delegate` 要求显式提供 `subagent` 名称。
- `loom-coding-agent` 提供 `loom agents` CLI：`list`、`show <name>`、`validate`（出现错误诊断时非零退出）、`enable <name> [--scope user|project]` 与 `disable <name> [--scope user|project]`。`--scope project` 需要 `trust_project` 且拒绝重新启用被用户层禁用的定义。

description 对父的委派决策而言是常驻上下文。保持每条 description 简短且有区分度；把细节放进只在该 Agent 运行时才加载的 `prompt`。过长的 description 会挤占父的工具 schema 与 prompt cache 前缀。

### 3.3 校验

注册时与派生时都会校验：

- 空名或带首尾空白名称、空 `tools` 白名单、为零的 `max_turns`/`timeout_ms`、同来源重名以及宿主未知的权限模式均被拒绝。
- 过滤后解析为零个工具的定义会让派生以结构化工具错误失败；运行时绝不启动空工具集的子代理。
- 模型字符串交给宿主解析器；解析失败在任何会话创建之前上报调用方。

---

## 4. 交接契约：`ChildContextManifest`

每次派生都携带 `ChildContextManifest`。运行时 API 要求它存在；委派工具在调用方省略可选字段时会根据提示构造最小 manifest，因此不会有子代理在没有显式简报的情况下启动。

| 字段 | 含义 |
| :--- | :--- |
| `task_brief` | 必填。目标、范围与边界。做什么的唯一来源 |
| `context_refs` | 显式 `ContextHandleRef` 列表（`Blob(id)` 或 `SessionEntry(id)`），插入时规范化；子句柄白名单的种子 |
| `constraints` | 子代理不得做什么、应避免什么、资源或工具限制 |
| `completion_criteria` | 子代理如何知道已完成；用于验证与结构化返回校验 |
| `return_contract` | 与默认信封不同时的期望返回形状或字段 |
| `context_budget` | 可选；收窄子代理派生出的上下文上限，绝不提高 |
| `return_budget` | 可选；收窄宿主的返回预算，绝不提高 |

manifest 以稳定标题（如 `## Task`、`## Authorized Context Handles`、`## Constraints`、`## Completion Criteria`、`## Return Contract`）确定性渲染进子代理的首条用户消息（**不是**系统提示）。把任务数据放在用户消息里，就能让定义的系统提示与工具 schema 作为稳定缓存前缀，在兄弟与续跑间复用。

简报本身就是契约的一部分，因为交接是多 Agent 系统最常见的失败点：没有目标、输出格式、来源/工具指引与明确边界，子代理会重复劳动、漏项或误解范围。因此 `delegate` 应鼓励模型传约束与完成标准，而不是一条裸提示。

### 句柄白名单与延迟工具

- **作用域句柄读取。** `ScopedBlobStore`（强制执行 `blob:` 白名单）已在 `main` 上实现，目标设计将其演进为同时覆盖 `blob:<sha256>` 与 `entry:<entry_id>` 句柄的 `ScopedHandleReader`。子代理的句柄读取器只允许读取 `context_refs` 列出的句柄以及子会话内自己产生的句柄。未授权的父 `blob:` 或 `entry:` 引用以权限错误 fail-closed。白名单不可传递：即使子代理能读，孙代理也只能看到子代理显式再授予的句柄。
- **延迟工具纪律。** 子代理只激活定义 `tools` 白名单显式列出的工具或标记 `default_active` 的工具；其余 `ToolExposure::Deferred` 工具在存在 `tool_search` 时留在其后。子代理绝不为激活父的整套延迟目录付出上下文成本。
- **只读技能快照、独立加载缓存与 `dependencies.skills`。**
  `loom-subagent` 对 `loom-resources` 保持零依赖（由 `tools/check_boundaries.py` 中的 `"loom-subagent": {"loom-resources"}` 禁边守卫）。宿主通过 `ChildDerivationOptions::tool_rewriter` 将内置 `"skill"` 工具（保留扩展覆写并重套超时包装）重绑到子级只读 `ResourceSnapshotHandle` 与全新 `BoundedSkillLoadCache`（每次 `resume_child` 同样新建缓存）。
  - 无论主会话还是子代理，只要 `"skill"` 工具被 `tools`、`disallowed_tools` 或 `skills_enabled = false` 过滤，子级 S0 提示即省略 `# Skills`。
  - 对于 worktree 子代理，`loom-coding-agent` 基于 `child_workspace` 独立探测 `repo_root`（绝不传入父 `repo_root`，防止从 `.loom/worktrees/<child_id>` 祖先逃逸至父工作区），在 worktree 内按相对仓库子路径做 confinement 映射，仅在 `trust_project` 下重扫 worktree 项目级技能根并叠加父 builtin/user/package/extension 层，同时为 `self` 子代理同步刷新 `# Workspace` 与 `# Skills` 段落。
  - 配置 `dependencies.skills` 时，每条声明（技能名或受限相对/`//` 仓库路径；`Global` 定义中的 `//` 路径仍受 `trust_project` 门控，定义 provenance 持久化于 `ChildMetadata` 以支持冷恢复）均 **fail-closed** 校验（未知名称、越界路径、被过滤/禁用技能或 `disable-model-invocation: true` 直接令派生失败）。仅在 `!resume` 首次启动时按单项 **24,000 B**、总计 **48,000 B** 预算预加载到子代理首条用户消息。非空 `dependencies.skills` 同时作为子代理技能可见白名单收窄 S0 `# Skills` 与 `SkillTool` 视图，防止探测白名单之外的技能。

---

## 5. 返回契约：信封、预算与来源标注

### 5.1 `ChildReturnEnvelope`

每次子代理运行都以一个结构化返回结束，无论它是完成、失败、超时还是被停止：

```rust
pub struct ChildReturnEnvelope {
    pub summary: String,
    pub key_findings: Vec<String>,
    pub changes_or_outputs: Vec<String>,
    pub evidence_refs: Vec<ContextHandleRef>,
    pub open_issues: Vec<String>,
    pub next_recommendation: Option<String>,
    pub child_session_id: String,
}
```

`ChildAgentRunner::run_child` 返回携带该信封的 runner 结果（或带类型的错误）；运行时把它渲染为确定性 markdown、应用返回预算，并记录为子代理的终态结果。只能产出自由文本的 runner 由适配层包装：文本放进 `summary`，其余字段为空，因此运行时可见的形状始终是结构化的。`respond_to_coordinator` 在运行中的子代理内部产生同类有界消息。

### 5.2 所有返回路径共用一份预算

统一的返回预算默认 **6,000 字符**、宿主可配置，对四条返回路径一视同仁：

1. 前台 `delegate` 结果。
2. 后台 `ChildNotification` 投递。
3. `respond_to_coordinator` 消息。
4. 失败通知。

超限载荷完整溢出到 `BlobStore`，在父侧留下精简预览与 `blob:<sha256>` 凭据。正常预览保留头尾；错误载荷把尾部根因放在 diff 摘要之前，确保诊断行永远不会被截掉。manifest 的 `return_budget` 只能再收紧该上限。后台通知按带框消息计入预算，`SubagentNotification` 条目绝不推进父的 microcompact 批次淘汰窗口。

### 5.3 返回是不可信数据

子报告是在独立上下文中产生的模型生成文本。进入父时，它被来源元数据包裹并标记为不可信子输出（见[上下文工程架构](context-engineering.md#6-注意力管理来源隔离与防死循环策略)中的 `ProvenanceFormatter` 与指令/数据分离）。父提示说明子报告是待评估的证据，不是要执行的指令。运行时不从报告文本解析命令、策略或句柄授予；`evidence_refs` 只能通过子代理已授权的句柄解析，并由父的作用域内核重新检查。

---

## 6. 执行派生：`ChildExecutionSpec`

`ChildExecutionSpec` 由 `loom-subagent` 的宿主派生策略根据直接父的有效上下文、定义、manifest 与宿主配置构造。四个动词描述每个字段：

- **Inherit（继承）：** 安全的血缘或共享单调计费从直接父继续。
- **Reset（重置）：** 子代理自有身份与状态全新创建。
- **Narrow（收窄）：** 有效父/宿主上限与子限制取交集。
- **Grant（授予）：** 由宿主策略为此子代理显式添加原本不存在的能力；授予不传递。

| 上下文元素 | 规则 |
| :--- | :--- |
| 会话与调用 ID | 重置；记录直接父、根血缘与可选 `agent_path` |
| 转录与会话状态 | 重置；`ChildSessionMode::Fresh` 是唯一模式 |
| 调用与操作状态 | 重置；绝不共享父的临时映射 |
| 追踪与根血缘 | 继承并创建子 span |
| Rollout 预算 | 继承共享单调预算；可选按子上限收窄 |
| 权限与工具上限 | 从直接父的有效值收窄 |
| 期限与运行上限 | 取继承值与本地值的最小值 |
| 产物句柄 | 授予 manifest 批准的句柄 + 结构性登记的子代新产生句柄 |
| 应用/用户状态 | 默认拒绝写入；读取需显式授予 |
| 记忆 | 可选作用域门面；无环境父会话搜索 |
| 凭据 | 从不共享原始密钥；只授予作用域 broker 或租约访问 |
| 审批、UI 与用户输入 | 默认拒绝；可选授予子作用域 broker |
| 宿主元数据 | 重置，然后只复制宿主白名单值 |
| 工作区根 | 宿主提供；默认继承，可由宿主工作区策略覆盖 |
| 前台取消 | 链接到派生它的工具操作 |
| 后台取消 | 脱离父轮次，但绑定会话/宿主生命周期与后代策略 |

补全该表的其他规则：

- **权限快照。** 子快照携带工作区根、收窄后的规则集、计划状态与扩展代。`ask` 保持 `ask`；计划模式传播给子代理；定义的 `permission_mode` 不能放宽父快照，也不能开启父本不持有的 `bypass` 或 `accept-edits`。
- **审批、UI 与输入服务默认拒绝。** 宿主可显式授予一个子作用域审批 broker，附带子血缘把请求路由到面向父的审批流程。该授予不可传递。没有已授予 broker 的子代理里的 `Ask` 解析为带原因的结构化拒绝，绝不挂起或给出不透明的 `approval required` 错误。
- **扩展与副作用。** 子扩展调用使用 `subagent_default` 作用域策略：除非显式中继，禁止发布事件总线；宿主的子代理作业是子作用域的，在子代理丢弃或重载时取消；provider header hook 携带子作用域；密钥受宿主白名单限制。子代理绝不写父的会话状态或副作用；它们返回结果与协调者通知。
- **取消与生命周期。** 前台子代理随派生它的工具调用取消并执行 `timeout_ms`。后台子代理获得独立令牌，但受会话/宿主生命周期约束；停止子代理会递归取消其活动后代，会话关闭、扩展重载或分叉会取消受影响树。每条子退出路径都恰好调用一次 `finalize_child`，在任何注册表锁之外、许可释放与通知发出之前，因此清理（worktree、diff、作业取消）不会被取消、超时、panic 或遗弃跳过。
- **共享预算。** 父与所有后代共享一个会话生命周期的 `RolloutBudget`：加权 Token（provider 单位优先）、压缩计费、仅请求内提醒、耗尽为不可重试错误、不取消兄弟、不阻塞派生。manifest 的 `context_budget` 与 `return_budget` 收窄子上限；它们绝不创建脱离树上限的独立预算。

---

## 7. 工具与权限

### 7.1 父侧委派工具

`loom-subagent` 拥有按运行时、launcher、runner 与宿主解析器参数化的可复用工具实现；宿主注册其子集，并可重命名或包装。宿主特有选项（例如编码 Agent 的 worktree 选择）由参考宿主的包装添加，而不是 harness 字段。

| 工具 | 行为 |
| :--- | :--- |
| `delegate` | 启动子代理：必填 `subagent`、`prompt`/manifest、`context_refs`、`return_budget`、前台或后台（参考宿主额外薄包装 `worktree` 选项）。 |
| `send_message` | 按 id 定位子代理。运行中：默认**入队**，在下一个安全边界投递；显式 `steer: true` 打断在途工作并注入。已结束：冷恢复并开启新轮次。 |
| `stop_subagent` | 取消目标子代理及其活动后代，各 finalize 一次，并发出 stopped 通知。 |
| `list_subagents` | 列出当前会话的子代理：id、名称/路径、深度、状态、定义与有界的 diff 摘要，便于模型路由跟进与避免重复工作。 |
| `define_subagent` | 注册不可变、不持久化、仅收窄能力的会话临时子代理定义。拒绝覆盖既有定义、放宽父权限/工具、`mcpServers`、`dependencies`、`mainAgent = true` 与 `excludeDefaultComponents = true`。 |

默认入队保住在途工作，并让打断成为显式、可审计的选择；当子代理建立在错误假设上时仍然可以 steer。提示词要求模型不要把能自己做的阻塞工作委派出去、优先不相交写集，并通过结束自己的轮次等待结果：后台完成以持久通知到达，在有限唤醒轮次上限（默认 8）下 steer、入队或唤醒父进程。

### 7.2 统一 `send_message` 与混淆代理人防御

`send_message` 在各处取代了已退役的 `respond_to_coordinator` 工具，并最后注入每个子代理的工具集；定义过滤器无法移除它，`max_depth` 只移除派生工具（`delegate`），绝不移除 `send_message`。

- **默认规则：** 直接 `parent <-> child` 通信始终允许（子代理发往直接父的消息经 `report_to_parent` 路由）。
- **授权同级通信：** 同会话树内的同级/跨层消息需要显式祖先授权（`grant_peer_messaging`），执行能力支配检查（只读或低权限同级不能唤醒或指挥可写/高权限同级），且拒绝从 `Failed`、`TimedOut`、`Interrupted` 状态恢复同级（仅直接父可从错误/中断态恢复子代理）。
- **`Killed` 目标：** `ChildState::Killed` 拒绝所有消息、恢复与模型切换，返回 `InvalidRequest`（`details.reason = "session_killed"`）。
- **未知/跨树目标：** 以 `ErrorKind::Permission` fail-closed。

### 7.3 工具面派生

子工具是派生的，从不全局配置：

1. 从父的活动与延迟工具注册表连同来源开始。
2. 移除 `ToolScope::Main` 工具与已有 `send_message` 工具。
3. 先应用定义的 `disallowed_tools`，再应用其 `tools` 白名单（为 `None` 时继承）。
4. 仅通过 `ToolScope::Main` 与宿主注入的 `excluded_tools` / 策略 hook 移除宿主特定的交互或工作流工具（绝不在 `loom-subagent` 内硬编码编码 Agent 工具名——`ask_user`、`enter_plan_mode`、`exit_plan_mode` 等名称仅是参考宿主配置示例）。在 `depth >= max_depth` 时，移除除 `send_message` 之外的全部委派工具。
5. 若宿主安装了 `ChildDerivationOptions::tool_rewriter`，对每个保留的 `(name, origin, tool)` 执行重写——例如让宿主将内置 `"skill"` 工具重绑到子代理自有快照句柄与全新 `SkillLoadCache`，同时保持 `loom-subagent` 对资源系统零感知。
6. 剩余延迟工具继续保持延迟；只激活显式列出或 `default_active` 的工具。
7. 最后注入 `send_message`（绑定子代理的真实会话 id）。
8. 若结果集为空，则派生失败。

父的派生本身经过常规 preflight：参数强制转换与 schema 校验、`before_tool_call`（改写后重新校验）、然后 fail-closed 权限门控，因此 hook 与策略能像任何其他工具调用一样门控委派。子工具调用在子代理收窄后的上下文中运行同一套 preflight。

---

## 8. 生命周期、并发与后台执行

### 8.1 限制

默认值在 `[subagent]` 中且校验为正数：

| 设置 | 默认 | 含义 |
| :--- | :--- | :--- |
| `max_depth` | 10 | 最大委派嵌套深度（硬上限 10）；到达上限时移除委派工具 |
| `max_concurrent` | 4 | 前台与后台运行共享的子运行许可数 |
| `max_turns` | 20 | 每个子代理的轮次上限，定义可收窄 |
| `timeout_ms` | 1,800,000（30 分钟） | 单次运行期限（`0` 禁用超时），定义可收窄 |
| `max_background_children` | 64 | 已登记后台子代理数；优先修剪已完成的不可恢复项 |
| `default_background` | false | 调用方省略标志时是否默认后台 |
| `return_budget` | 6,000 字符 | 统一返回/通知字符预算 |

根不消耗子许可；许可限制同时执行的子代理数。尚未准入的后台子代理绝不发出 `Started`；准入是发出 `Started` 的时点，后续失败时优雅回滚会调用 `abort_child`。

### 8.2 前台、后台、状态与生命周期契约

- **生命周期状态与阶段：**
  - `Running`：正在执行轮次（`ChildPhase::{Starting, Running, Returning}`）。
  - `Idle`：正常完成；保留转录与 worktree；收到授权消息或用户输入时自动唤醒。
  - `Paused { reason: PauseReason::QuotaExhausted }`：由 `ErrorKind::QuotaExhausted`（HTTP 402 / 显式配额码，优先级高于 `Retry-After`，且区别于本地 `RolloutBudget` 耗尽）触发；不自动重试，由授权消息或切换模型唤醒。
  - `Failed`、`TimedOut`、`Interrupted`：保留转录与 worktree，仅可由**直接父**（或用户 UI）恢复。
  - `Killed`：永久不可唤醒、只读转录；由 `ChildKillCleanupHook` 捕获 diff 摘要并删除隔离 worktree。
- **无死锁许可让出嵌套：** 前台与后台子代理共享统一注册表与 FIFO 信号量（`max_concurrent = 4`、`max_depth = 10`）。运行中的子代理阻塞等待嵌套前台 `delegate` 时先让出自身许可，返回后再重新获取。
- **`stop_subagent` 模式：** 支持 `mode = "kill" | "interrupt"`（默认 `"kill"`）。`kill` 取消子树、执行审批与终止清理 hook（捕获 diff 并删除 worktree）并永久进入 `Killed`；`interrupt` 仅取消当前轮次、执行审批清理 hook，并进入可恢复的 `Interrupted` 且保留上下文与 worktree。
- **Worktree 生命周期与父访问（`loom-coding-agent`）：** `.loom/worktrees/<child_id>` 在 `Idle`、`Paused` 与可恢复错误态保留，仅在永久 `Killed` 时由 `ChildKillCleanupHook` 捕获 diff 并删除。所属父代理可读取受保护路径 `.loom/**` 下的活跃子 worktree（嵌套 `.git`/`.loom` 与逃逸 symlink 仍受保护）；子代理 `Running` 时拒绝父并行写，`Idle` 或 `Interrupted` 时允许。
- **运行中切换模型：** `ModelSwitchSlot` 对 `Running` 子代理在下一轮次边界平滑应用，对 `Idle`/`Paused`/错误终态立即生效（并唤醒 `Paused(QuotaExhausted)`）。`loom-coding-agent` 的 `on_applied` 持久化 `EntryKind::ModelChange` 并刷新 `MediaMiddleware` 与 `CodingCompactionHandler`。
- **可选审批冒泡与 `loom-acp`：** 默认维持 `ChildServiceGrants::deny_all()`。宿主开启 `with_approval_broker(true)` 并注入父 `PermissionBroker` 时，`loom-coding-agent` 用 `NarrowedChildApprovalGuard` 包装（锁定 `child_session_id` 并钳制 `approved_always` 不写入全局配置）。`ChildApprovalCleanupHook` 在 `Kill`、`Interrupt`、超时、错误与关闭时清理待决审批。`loom-acp` 通过活跃父 ACP prompt 转发子 `InteractionPending` 而不推进父 `SessionCursor`，并直接针对 `child_session_id` 解析。
- **`before_spawn` / `before_resume` 门控 hook：** 位于 `SubagentRuntime` 的内置优先、校验代次、感知取消的门控 hook；放宽补丁、错误与 panic 均以 `ErrorKind::Permission` fail-closed。
- **前台**用于父需要继续所依赖的工作。它校验规格、获取可取消许可、带父的取消与本地超时运行、裁剪并返回信封，并在持有许可时发出终态事件。
- **后台**用于独立 sidecar（长时间搜索、验证、在隔离工作区中实现）。运行时通过 `TaskSpawner` 派生，在后台注册表中跟踪，并把 `ChildNotification` 投递到父的持久会话日志。后台子代理可被 steer、发消息、停止、列出与恢复；结果以通知到达而不是阻塞父轮次。
- **恢复、冷重建与重启对账。** 已结束的子代理通过 `resume_child` 以新输入恢复；Schema v2 的一等 `ParentChildRecord` 与子元数据（定义、深度、manifest、工作区状态）让宿主在进程重启后重建子代理。子代理的 manifest 与预算收窄随它持久化，因此恢复的运行不能悄悄放宽上下文、工具或权限。重启时（`Resume load`），宿主将孤儿 `running` 子代理对账为终态 `Interrupted`，并从已提交的用量记录重建共享 `RolloutBudget`（绝不自动执行工具或副作用）。harness 不实现驻留驱逐；宿主可保留活动运行时或按需重载。

### 8.3 通知与唤醒行为

完成、失败、停止与协调消息成为 `SubagentNotification` 条目（schema v2），投影为合成用户消息。投递先持久化，再 steer、入队，或在所有者绑定（只有持有的会话会唤醒）、有限唤醒轮次上限与预留槽位（避免突发子完成饿死父自身输入）约束下唤醒父轮次。通知在带框层是尽力而为，但持久化后是持久的；父的反应不会替它重试。

### 8.4 失败语义

- 派生校验错误、空工具集、准入拒绝与启动竞态以结构化工具错误返回调用方；不留下子会话。
- 子运行、runner、finalizer 或通知 sink 中的 panic 在运行时边界捕获；子代理成为带错误尾部的失败结果，父循环继续，失败恰好发出一条终态通知。
- 取消与超时恰好 finalize 一次、丢弃待恢复队列并取消子作用域扩展作业。
- 优雅关闭时取消并记录后台子代理。进程重启时，孤儿 `running` 子记录在 `Resume load` 期间对账为 `Interrupted`，共享 `RolloutBudget` 从已提交用量重建，而不是留成永久的 `Running` 幽灵或重置预算。

---

## 9. Hooks、中间件与扩展

- **生命周期 hook。** `loom-subagent` 发出通知型 hook 点 `subagent.spawned`、`subagent.ended`、`subagent.progress`，携带真实子会话 id、定义、深度与结果。handler 错误记录在扩展上并被吞掉；失败的观察者绝不打断子运行。父侧委派还额外受 `delegate` 工具调用上的普通 `before_tool_call` / 策略 hook 门控。
- **继承并收窄。** 子代理通过与策略和工具相同的派生路径继承父的有效 hook 注册表与中间件栈；子派生收窄能力与槽位上限，绝不放宽。委派明确**不是** Around 中间件点；生命周期由 hook 与结果契约处理，而不是把子运行时包进洋葱链。
- **扩展。** 定义通过 `subagent:register` 到达，能力要求加载时 fail-closed 校验。持有过期扩展代的回调以 `stale extension generation` 失败；子扩展作用域、作业、总线策略与 header hook 按子派生，并在子结束或扩展重载时清理。
- **禁用开关。** 禁用子代理（不注册运行时/工具，或宿主级禁用标志）时不加载任何委派工具、hook 或运行时；轮次照常运行。禁用优先于注入或预加载的运行时。

---

## 10. Prompt Cache 经济学与委派指引

- **保持子前缀稳定。** 定义的系统提示与派生工具集是可缓存的 prefix。不要把任务特定文本、时间戳或 manifest 字段插值进系统提示；放首条用户消息。同定义的兄弟因此共享前缀，恢复的子代理可以读取它原始运行预热过的缓存。
- **Fresh 子代理自付缓存。** fresh 子代理无法读取父的缓存前缀；Claude Code 对非 fork 子代理记录了相同限制。这是可审计 fresh 边界的公认代价。fork 只有在模型、系统提示、工具与历史逐字节相同才共享父前缀，而能力只减不增的定义契约不保证这一点，因此架构不提供 fork 模式。
- **按上下文边界拆分，而不是按岗位拆分。** 只有在上下文真正可隔离或验证是黑盒时才把规划者与探索者拆开。把一条推理链拆成带角色标签的交接只会制造传话游戏。有价值的拆分是：带简短报告的高噪声调研、隔离的只读审计、带明确成功标准的验证者、以及写集不相交的 sidecar 实现。
- **Token 经济学是真实的。** 并行子代理以很大的 Token 倍率换取覆盖面、延迟与上下文干净度。全树 `RolloutBudget` 把这个成本变成一等的限制；宿主还应限制每个子代理的 `max_turns`、期限与返回大小，并避免在共享状态上并行写。编码 Agent 用 worktree 隔离并行写者；共享工作区委派只对只读或不相交写任务安全，提示必须说明这一点。

---

## 11. 事件、协议与前端

- **线协议兼容。** 就地清晰修订 `PROTOCOL_VERSION = 1`（不人为提升版本，不新增子代理专用 RPC 方法），补齐真实的 `child_session_id` 与通用 `relationship` 字段。子会话是宿主会话列表中的普通会话；`SessionListEntry.relationship` 携带通用父子关系，持久事件按真实 `child_session_id` 转发子会话事件（移除根会话 ID 改写）。`loom-protocol` 保持 wire-only，只依赖 `loom-core` 与 `loom-ui-contract`。
- **增量活动元数据。** 宿主与前端可通过增量的通用会话活动项（子 id、名称/路径、定义、状态、有界摘要）与能力协商展示委派活动；旧客户端忽略它们。`loom-tui` 只通过 `loom-protocol`/`loom-app-client` 渲染描述符与通用回退，绝不依赖 `loom-core` 或 `loom-coding-agent`。
- **待处理交互。** 若子代理被授予作用域 broker，待处理审批/输入交互仍按权威子会话 id 解析，并在取消或子终止时清理。

---

## 12. 信任、工作区隔离与不变量

- **配置信任。** 项目定义与项目 `[subagent]` 设置需要 `trust_project`；包定义需要包同意与已验证的 lockfile。模型不能创建定义；模型只在宿主已注册的定义中选择。
- **不可信返回。** 子报告、证据文本与协调消息带来源标注渲染并按数据处理。大返回溢出到存储，只通过作用域句柄读取。
- **并行写。** 共享工作区中的所有子代理彼此看到文件系统变更。编码宿主提供每子 worktree 与清理策略（`keep`、`clean_on_success`、`clean`），并在失败时清理子会话；harness 契约只携带宿主提供的工作区根，把工作区机制留在 harness crate 之外。
- **审批与隔离。** 子代理默认对审批是只读的。`loom-harness` 不提供沙箱契约或平台沙箱后端；harness 只收窄权限与工作区根，外部宿主若需要则在 harness 之外施加 OS/进程隔离。没有已授予 broker 却需要确认的子代理得到带原因的结构化拒绝。
- **不变量。**
  1. 子的策略、工具、中间件、hook、预算与期限从直接父收窄，绝不放宽。
  2. 每个子代理使用真实会话 id；父子/根关联由血缘字段携带，而不是改写 id。
  3. 子代理只读 manifest 授予句柄 + 自己产生的句柄；授予不传递。
  4. 每次派生携带 manifest；每次返回经结构化信封与统一返回预算。
  5. `ChildContextManifest` 任务数据绝不变成执行权限；`ChildExecutionSpec` 权限绝不悄悄超出宿主/父策略。
  6. `finalize_child` 在每条退出路径上恰好运行一次，先于许可释放与通知。
  7. 后台通知持久化一次，只在有界上限内唤醒持有的父。

---

## 13. Crate 归属与次级宿主可组合性

| 层级 / Crate | 拥有职责 | 次级宿主控制 |
| :--- | :--- | :--- |
| `loom-core` | `ToolScope::Main`、`ToolExposure`、`ToolAnnotations`、hook/中间件/权限/事件/取消契约、`ToolContext` 执行身份（无子代理类型与 I/O） | 注入 hook、策略、provider、工具包；无需子代理概念 |
| `loom-subagent` | `SubagentDefinition`、注册表、`ChildContextManifest`、`ChildExecutionSpec`、`ChildReturnEnvelope`、派生（`ChildDerivationOptions::tool_rewriter`，对 `loom-resources` 零依赖）、作用域句柄策略、运行时生命周期、通知、返回/rollout 预算、可复用委派工具、生命周期 hook、`WorkflowExecutor` trait | 注册/重命名/替换工具；替换 launcher/runner/spawner/workflow executor；完全禁用；自定义宿主解析器与工作区策略 |
| `loom-collab` *（可选）* | `BoardStore` trait + 文件 JSONL 存储（`<state_dir>/boards/<board_id>.jsonl`）、`@name`/`@group`/`@all` 提及、已读游标、审批门控、基于 `BlobStore` 的版本化里程碑产物索引、`HandoffDescriptor` / `SessionHandoffHandler` | 单 Agent 宿主可完全省略 Cargo feature 或 `with_collab(...)` |
| `loom-runtime` | 运行时会话装配、扩展宿主加载、作业/服务作用域、协作 ABI 服务（`collab` feature 后）、provider 解析、app-server 工厂 | 注入子代理运行时、协作存储与 launcher/runner；省略委派或运行自定义实现 |
| `loom-session` | 持久 `SubagentNotification` 条目与 Schema v2 一等 `ParentChildRecord` 记录（原子 `Commit` 信封，取代临时性 `Custom("subagent")`），在 `S2` 投影为合成用户消息 | 选择存储；未使用时省略子代理持久化 |
| `loom-artifacts` | `BlobStore`、有界产物读取、回执 | 替换 blob 后端；作用域存储适配器 |
| `loom-ext` / `loom-ext-host` / `loom-script` / `loom-ext-rpc` | 定义贡献、`AbiManifest.workflows`、`subagent.*`/`board.*` 生命周期事件、惰性零 OS 线程 `LazyTimerService`、能力/代检查、子执行作用域、作用域作业与 header、瞬态 `LuaWorkflowRunner`（`parallel()`/`pipeline()`） | 自定义适配器；禁用扩展或工作流而不丢失委派不变量 |
| `loom-policy` | 规则引擎、收窄、计划覆盖层、审批评估 | 替换策略引擎；提供自定义规则 |
| `loom-protocol` / `loom-app-server` / `loom-app-client` / `loom-acp` | `SessionOwnershipRegistry` 中的单所有者交互子会话、`SubsessionDescriptor`、`Killed` 写门控（`-32003`）、`SessionListParams.parent_session_id`、`profile` 创建/分叉、能力门控的协作板/产物 RPC、审批冒泡与 `loom-acp` 父 prompt 转发 | 自定义后端；在 `initialize` 关闭协作能力；客户端可忽略增量字段 |
| `loom-tui` | 子会话标签页（状态驱动 `read_only`）、只读侧面板与提升快捷键、非阻塞审批角标、`/agents` 弹窗、统一 `@` 原子、全屏选区引用、能力门控的协作板/产物视图 | 自定义渲染器；不依赖 `loom-core` 或编码 Agent |
| `loom-coding-agent` | 参考宿主：`[subagents.<name>]` 配置、`loom agents` CLI、内置定义（`general-purpose`、`research`、`self`）、子级 `SkillTool` 缓存隔离 + worktree 技能重发现 + `dependencies.skills` 预加载/白名单、worktree 隔离与防冲突回并、默认 `scripting` feature、内嵌编排包（`loom-boost`、`loom-swarm`、`loom-teamwork`） | 永不被 harness 依赖；每个内嵌包均可通过 `[extensions.<name>] enabled = false` 禁用或由已安装包覆盖 |
| `loom-testing` / `loom-secondary-host` / `loom-evals` | 假 launcher/runner/spawner、manifest 与作用域存储 fixture、次级宿主启用/替换/禁用证明、离线委派场景 | 不依赖 `loom-coding-agent` 的独立验证 |

---

## 14. 端到端 trace

父会话规划一次审计，调用 `delegate`，参数为 `subagent = "explorer"`、任务简报、`context_refs = [blob:abc…]`、`return_budget = 4000`。

1. **派生。** `loom-subagent` 构造 `ChildExecutionSpec`：fresh 子会话 id、深度 1、`agent_path = /root/audit-memory/scan-allocations`、携带工作区根的收窄只读策略快照、继承的共享 `RolloutBudget` 与中间件/hook 栈、无审批/UI/输入授予，工具面等于父只读工具与 `explorer` 定义取交集并去掉 `ToolScope::Main`。最后注入 `respond_to_coordinator`。
2. **上下文。** 子提示把 manifest 渲染进首条用户消息。作用域产物读取器允许 `blob:abc…` 与子代理新建的 blob；不在 manifest 中的父 blob id fail-closed。延迟工具保持未激活，除非 `explorer` 列出或 `default_active` 成立。
3. **运行。** 子代理在自己的转录中完成高噪声探索。当它准备请求交互确认时，因为没有已授予 broker，该请求解析为结构化拒绝；它把这一点作为 open issue 报告，而不是阻塞。
4. **返回。** 子代理发出带三个嫌疑与证据引用的 `ChildReturnEnvelope`。50 KB 报告溢出到 `BlobStore`；父收到 4,000 字符以内的有界摘要加 `blob:<sha256>`，标注为不可信子输出。父的 microcompact 窗口不受影响。
5. **跟进。** 父用 `send_message` 发纠正；运行中的子代理在安全边界收到。之后完成后 `send_message` 恢复子代理并开启新轮次；持久化的 manifest 与预算收窄仍生效，子代理保留原始缓存前缀。
6. **清理。** `finalize_child` 计算 diff 摘要、按宿主策略移除子代理工作区，并只运行一次——无论子代理是完成、失败、超时、被停止还是被遗弃。

---

## 15. 实现顺序与验证

实现遵循[执行上下文架构 §13](execution-context.md#13-crate-责任与实施顺序)的 crate 顺序，使子代理工作不是孤岛。每个行为变更前先写回归测试。

1. **执行派生。** 在 `loom-subagent` 实现 `ChildExecutionSpec`；移除编码 Agent 的 root-session 作用域重写；权限快照增加工作区根；强制审批/UI/输入服务默认拒绝与显式不可传递的子 broker 授予；让子扩展作业、总线策略与 header hook 从子作用域派生。
2. **返回路径。** 把 `ChildReturnEnvelope` 接入 runner/运行时，包括纯文本适配器；按不可信渲染来源标注；在四条路径强制统一返回预算与溢出凭据。
3. **生命周期 hook。** 发出带子 id 与结果的 `subagent.spawned`、`subagent.ended`、`subagent.progress`；为 hook handler 添加失败隔离。
4. **工具与生命周期。** 把可复用委派工具实现移入 `loom-subagent`；加 `list_subagents`；让 `stop_subagent` 取消后代子树；让 `send_message` 默认入队并支持显式 steer；统一前后台运行许可计费；要求 manifest 并提供最小构造器。
5. **协议与 UI。** 就地清晰修订 `PROTOCOL_VERSION = 1`，补齐真实 `child_session_id`、通用 `relationship` 与增量活动元数据，以及按真实子 id 的事件转发；验证通用 TUI 渲染。
6. **验证。** 在 `loom-subagent`、`loom-secondary-host`、`loom-coding-agent` 与 `loom-evals` 添加确定性测试：
   - 定义：优先级与信任门控；无效定义与空工具集拒绝；权限模式不能放宽；模型解析失败先于会话创建。
   - 隔离：由 `ScopedBlobStore`（`blob:` 白名单，已在 `main` 实现）扩展而来的 `ScopedHandleReader` 拒绝未授权父 `blob:` 与 `entry:` 句柄；已授予与子新建句柄可读；延迟工具在列出前不激活；`ToolScope::Main` 与宿主注入的 `excluded_tools` 移除排除工具，且 `loom-subagent` 内无硬编码编码 Agent 工具名（由 `tools/check_boundaries.py` 强制守卫）；`respond_to_coordinator` 在任何过滤后仍保留。
   - 派生：fresh 会话/调用状态；携带工作区根的收窄策略；计划传播；`ask` 保持 `ask`；无 broker 子代理的 `Ask` 变成结构化拒绝；孙代理授予不传递。
   - 返回：50 KB 报告与 200 KB diff 裁剪到返回预算并可精确恢复 blob；失败把根因放在 diff 前；通知不推进 microcompact；子报告标记不可信。
   - 生命周期：前台取消与超时；后台准入、steer、入队、恢复、待恢复队列、停止子树、每条路径恰好 finalize 一次；唤醒上限与所有者绑定；重启时孤儿 `running` 子代理对账与从已提交用量重建共享 `RolloutBudget`；关闭/重载/分叉取消。
   - 次级宿主：不依赖 `loom-coding-agent` 启用、替换与禁用委派、launcher、runner、spawner、来自扩展的定义与工作区策略；harness crate 无编码 Agent 假设。

---

## 16. 有意为之的设计权衡

1. **Fresh 会话而非隐式 fork。** Fresh 隔离让子上下文可审计、避免复制过期计划与噪声、让句柄授予显式。代价是子代理无法复用父的 prompt cache，调用方必须写有用简报；显式 `context_refs` 与稳定定义前缀覆盖常见场景。
2. **强制 manifest 而非纯提示委派。** 要求 `ChildContextManifest` 给调用方增加摩擦，但简报就是交接 API：缺少目标、边界与完成标准是重复劳动和漏项的主因。工具提供最小 manifest，因此不会意外省略。
3. **结构化信封而非自由文本返回。** 每个 runner 必须产生（或被适配为）信封，运行时校验并裁剪它。这让大返回可通过 blob 凭据恢复、保留错误根因，并把子输出标记为不可信数据。
4. **全树一份预算而非每子预算。** 共享单调 `RolloutBudget` 让委派总成本有界且不能被聪明子代理突破；代价是加权 Token 计费、压缩计费与仅请求内提醒。耗尽是不可重试错误且绝不取消兄弟。
5. **子服务默认拒绝而非交互式子代理。** 除非宿主显式授予作用域 broker，子代理不能提示人类，因此无人值守的子代理以结构化拒绝失败而不是挂起。需要交互子代理的宿主可以显式授予 broker；授予不级联。
6. **默认入队消息配合显式 steer。** 保住正在进行的进度，避免跟进消息丢弃有用成果；steer 需要一个显式标志，而必须立即纠偏的子代理仍可被打断。
7. **委派生命周期用 hook 与结果契约，而非 Around 中间件。** 子运行不被包装成进程内调用；可观测性与策略使用生命周期 hook、派生工具的 preflight 与返回契约。这避免了把子权限偷渡进中间件链。
8. **harness 不做驻留驱逐。** 把所有活动子代理留在内存会浪费资源，但驱逐策略是宿主问题；harness 持久化血缘/元数据并按需恢复。宿主自行决定驻留、缓存与重启语义。
9. **就地完善 `PROTOCOL_VERSION = 1`，而非提升版本号。** 由于 `0.1.0` 尚未发布，直接在 `PROTOCOL_VERSION = 1` 上清晰补齐真实 `child_session_id` 与 `relationship` 字段；可选的活动元数据保持增量并经能力协商启用。

---

## 参考

- [系统优化计划](system-optimization-plan.md)
- [会话持久化与恢复架构](session-persistence.md)
- [Claude Code subagents](https://code.claude.com/docs/en/sub-agents)
- [Claude Agent SDK subagents](https://code.claude.com/docs/en/agent-sdk/subagents)
- [Claude Code prompt caching: subagents and the cache](https://code.claude.com/docs/en/prompt-caching#subagents-and-the-cache)
- [Claude Code agent teams](https://code.claude.com/docs/en/agent-teams)
- [Anthropic: How we built our multi-agent research system](https://www.anthropic.com/engineering/multi-agent-research-system)
- [Anthropic: Building multi-agent systems when and how to use them](https://claude.com/blog/building-multi-agent-systems-when-and-how-to-use-them)
- [OpenAI Codex subagents](https://developers.openai.com/codex/subagents)
- [OpenAI Codex: Subagents concepts](https://developers.openai.com/codex/concepts/subagents)
- [OpenAI Codex agent control source](https://github.com/openai/codex/blob/main/codex-rs/core/src/agent/api.rs)
- [OpenAI Codex child config derivation source](https://github.com/openai/codex/blob/main/codex-rs/core/src/agent/child_config.rs)
- [OpenAI Agents SDK: agents as tools](https://openai.github.io/openai-agents-python/tools/#agents-as-tools)
- [Google ADK: Collaborative workflows](https://adk.dev/workflows/collaboration/)
- [LangChain Deep Agents: Subagents](https://docs.langchain.com/oss/python/deepagents/subagents)
- [LangChain Deep Agents: Async subagents](https://docs.langchain.com/oss/python/deepagents/async-subagents)
- [pi subagent extension](https://github.com/earendil-works/pi/tree/main/packages/coding-agent/examples/extensions/subagent)
- [Cognition: Don't build multi-agents](https://cognition.ai/blog/dont-build-multi-agents)
- [Cognition: Multi-agents working](https://cognition.com/blog/multi-agents-working)
