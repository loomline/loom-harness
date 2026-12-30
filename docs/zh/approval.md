# `loom-harness` 审批与权限架构

[English](../approval.md) | 中文

> 配套设计记录：[2026-12-23-approval-system.md](../../.agents/notes/implemented/architecture/2026-12-23-approval-system.md) | 横切规划：[系统优化计划](system-optimization-plan.md)
>
> 状态：拟议架构。本文定义目标契约，不代表这些 API 已经落地。审批挂起、执行身份、状态与恢复由[执行上下文架构](execution-context.md)定义；规范提交与恢复语义见[会话持久化](session-persistence.md)；hook 拦截语义见 [Hooks 架构](hooks.md)；请求投影见[上下文工程架构](context-engineering.md)。

每个 Agent Harness 最终都会回答同一个问题：“这次工具调用能不能执行？”让人按 `y` 的提示框只是答案中最显眼的部分。完整答案横跨规则判定、实际要执行的已校验请求、被批准操作的身份、批准如何跨断线与重启存活、授权如何限定作用域或记忆下来，以及宿主如何防止实际执行的动作偏离已批准的内容。

审批弹窗只是 UX 控制，**不是安全边界**。如果实际执行的动作与展示的动作不同，如果宽泛的“始终允许”规则活得比用户看到的那次调用更久，如果确认提示是模型与文件系统之间的唯一防线，那么系统并不安全——只是话多。把审批当作与其它工具副作用同级的一等执行事件，绑定规范化动作，并走同一套挂起、身份与恢复契约，才能同时得到可用的自主性和站得住脚的边界。

`loom-harness` 目前已有这套系统的骨架——策略契约、规则引擎、持久化待处理交互以及三种交互前端——但这些部分还没有形成闭合契约。本文定义目标审批架构，并说明它如何与[执行上下文架构](execution-context.md)闭环：审批是挂起而不是错误；策略是确定性且带来源的；授权按作用域限定、需要时单次有效，并在恢复时重检。OS、容器与 VM 沙箱超出 `loom-harness` 的范围——审批提示与策略规则是 UX 和策略控制，不是 OS 隔离边界。

---

## 1. 为什么审批需要执行契约

难点不是弹出一个 modal，而是让五个独立事实围绕一次工具调用保持一致：

1. **身份**——哪个会话、调用周期、操作与尝试在发起请求。
2. **动作**——经过所有改写之后，最终校验通过、真正会执行的工具名与参数。
3. **决定**——谁在什么规则或模式下、以什么作用域做出的决定。
4. **生命周期**——待处理请求如何跨取消、断线、重载与进程重启存活。
5. **强制**——批准之后有什么机制阻止动作偏离，或超出策略本意允许的边界。

当前代码把这些事实分散在循环、broker、会话日志、协议与各个前端中：

```text
Model returns tool call
  -> run_tool_batch preflights every call sequentially
  -> preflight_tool_call validates args, runs before_tool_call, re-validates
  -> PolicyEngine evaluates -> Ask
  -> preflight awaits PermissionBroker inline (no operation id, no digest)
  -> app-server broker persists PendingInteraction, emits event, awaits oneshot
  -> TUI renders modal, sends interaction/resolve by interaction id
  -> broker resolves waiter; preflight executes tool; middleware may still rewrite
  -> all calls finished preflight? execute prepared batch in parallel
```

这种形态的具体失败模式：

- **审批没有绑定动作。** broker 收到的是原始参数，没有规范化摘要；preflight 之后运行的 `tool_call` middleware 仍能在执行前修改参数（`crates/loom-core/src/middleware.rs`，`crates/loom-core/src/tool_exec.rs`）。用户批准的内容无法证明就是实际执行的内容。
- **一个参数就能恢复用户从未见过的权限。** 对 `bash {"command":"cat foo"}` 选“始终允许”会生成仅命令规则；之后带 `workdir:"/etc"` 的调用被 `PolicyEngine` 升级为 `Ask`，又被仅按命令匹配的 `remembered_approvals` 短路回 `Allow`（`crates/loom-runtime/src/permission.rs`，`crates/loom-app-server/src/broker.rs`）。plan 模式的 `exit_plan_mode` 只有 `plan` 参数，于是“始终允许”静默变成工具级放行。
- **子 Agent 丢失升级逻辑。** `CodingPermissionSnapshot` 与 `SubagentPermissionSnapshot` 构建策略快照时不带 workspace root，导致子 Agent 永远不会触发 workspace 外 `Ask` 升级（`crates/loom-coding-agent/src/permission.rs`，`crates/loom-subagent/src/host.rs`）。
- **词法路径不是路径。** 路径规则只匹配规范化字符串，不解析符号链接；workspace 内有 `src/link -> /etc` 时，允许 `src/**` 的写操作可以逃出 workspace。只有 workdir 匹配做了 canonical 检查。
- **陈旧状态处理方向反了。** 恢复时把所有待处理交互都拒绝（`resolve_stale_pending`），崩溃安全恢复无从谈起；而第二个连接打开同一会话，又会否掉第一个连接正在等待用户回答的实时审批。
- **审批阻塞兄弟调用且永不过期。** 包括 broker 等待在内的全部 preflight 都发生在任何兄弟执行之前；不再应答的客户端可以让整个 turn 无限期卡住，因为没有审批截止时间。
- **子 Agent 无法询问。** 子 Agent 拿到策略但没有 broker，`Ask` 立即变成 `approval required` 工具错误，而不是宿主可授予的挂起。
- **非工具特权动作绕过策略。** 命令执行 RPC、扩展方法调用以及 hook 发起的模型请求级询问都没有审批路径。

[执行上下文架构](execution-context.md)已经定义了缺失的底座：invocation 与 operation 血缘、结构化工具副作用、`SuspensionRequest::ConfirmationRequired`、参数摘要绑定、单次授权、确定性恢复、并行批次挂起语义、子 Agent 默认拒绝派生，以及一等报文关联字段。本文让审批成为这套底座的消费者，而不是一个独立岛屿。

---

## 2. 审批即挂起

### 2.1 请求形态

策略判定与 broker 咨询不再作为 preflight 内部的 inline `await`。权限 gate 变为纯判定步骤，输出结果或**确认挂起**。

```rust
pub struct PermissionRequest {
    pub execution: ExecutionRef,            // session/branch/agent/invocation/operation
    pub frame: ExecutionFrame,              // step/model-call/operation attempt
    pub call_id: String,
    pub operation_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub argument_digest: [u8; 32],          // canonical JSON digest after all rewrites
    pub mode: PermissionMode,
    pub is_read_only: bool,
    pub annotations: ToolAnnotations,       // host-resolved, advisory
    pub origin: ToolOrigin,                 // host-stamped
    pub extension_generation: Option<u64>,
    pub reason: Option<ApprovalReason>,
    pub suggestions: Vec<PermissionUpdate>, // exact rules "always" would add
    pub policy_fingerprint: String,
    pub deadline: Option<Deadline>,
}

pub enum ApprovalReason {
    PolicyRule { rule_id: String, source: RuleSource },
    DangerousCommand { detail: String },
    WorkdirOutsideWorkspace { workdir: PathBuf },
    ProtectedPath { path: PathBuf },
    HookAsk { source: String },
    ToolRequested,
    HostPolicy,
}

pub struct SuspensionRequest {
    // ... existing CredentialRequired variant
    ConfirmationRequired {
        call_id: String,
        operation_id: String,
        tool_name: String,
        argument_digest: [u8; 32],
        reason: Option<ApprovalReason>,
        suggestions: Vec<PermissionUpdate>,
        scope_options: Vec<GrantScope>,
        extension_generation: Option<u64>,
        expiry: Option<Deadline>,
    },
}
```

请求刻意不携带 UI 状态，也不携带模型自撰文本。展示所需的一切都来自宿主计算的可信请求；强制所需的一切是摘要与身份。

### 2.2 Preflight 与批次语义

Preflight 顺序仍是确定的，按 assistant 源顺序串行：校验参数、执行 `before_tool_call` 改写并复验、解析有效工具元数据、评估策略与 hook gate，然后继续或发出挂起。规则与[执行上下文架构第 8.1 节](execution-context.md)一致：

1. 每个被准入的工具都跑到完成结果或挂起；第一个挂起不会取消兄弟调用。
2. 结果按源顺序收集。已完成兄弟的状态与 artifact effects 在挂起时提交一次。挂起尝试的未提交 overlay 被丢弃，因此恢复后的尝试恰好提交一次。
3. 完成结果与一条聚合挂起记录被规范持久化。所有挂起解决之前不会发起下一次模型调用。
4. 解决后，操作以新 attempt 恢复，逻辑 `operation_id` 不变；已完成兄弟保留其持久化结果。
5. 若 invocation 被取消，未解决操作得到结构化 `Cancelled` 结果，并在后续任何模型请求之前恢复工具调用/结果配对。

工具主体也可以通过仅限工具的 `ToolContext::request_confirmation` 能力发起确认。同样，返回 `Ask` 的 `model.request` hook 也走同一条 `SuspensionRequest::ConfirmationRequired` 路径（无 broker 或被拒绝时 fail closed）。策略询问、hook 询问与工具询问产生同一挂起形态，宿主因此只有一条解决路径。

### 2.3 解决结果

解决结果是结构化结果，而不是布尔值：

```rust
pub enum ConfirmationOutcome {
    Approved(GrantRef),
    Denied { reason: String, deny_rule: Option<RuleSpec> },
    Cancelled,
    TimedOut,
    Deferred { until: Option<Deadline> },
}
```

- `Approved` 携带单次授权，在操作 attempt 开始时消费。若宿主没有审批能力（无策略决定的 headless、被禁用的审批服务、`dont-ask`），挂起立即以带结构化原因的 `Denied` 解决——请求本身从不表现为工具错误；*决定*成为配对的工具结果，错误类型为 `ErrorKind::Permission`。
- `Denied` 返回模型可见原因，让模型改变策略而不是重复同一调用。带反馈拒绝是一等路径。
- `Cancelled` 跟随父取消，不得折叠成用户拒绝。
- `TimedOut` 区别于普通拒绝：宿主可配的审批截止时间到期，模型可见结果中按超时语义报告。
- `Deferred` 用于以挂起调用结束 turn 的宿主（进程外审批），每次响应最多一个延迟调用，之后在恢复时解决并重跑 gate 链。

恢复严格遵循[执行上下文架构第 8.1 节](execution-context.md)：解析权威 session/invocation/operation，复查扩展 generation 与当前策略，校验参数摘要与单次授权，以同一逻辑 `operation_id` 创建新操作 attempt，并在继续前保持工具调用/结果配对。

```mermaid
sequenceDiagram
    participant Loop as Core loop
    participant Gate as Permission gate
    participant Host as Host approval service
    participant UI as Client (TUI/REPL/ACP)
    Loop->>Gate: preflight(call, args, digest)
    Gate->>Gate: before_tool_call + validate + policy
    alt Allow
        Gate-->>Loop: execute
    else Ask
        Gate-->>Loop: SuspensionRequest::ConfirmationRequired
        Loop->>Host: persist suspension record (no duplicated args)
        Host->>UI: InteractionPending {execution, frame, digest, reason, suggestions}
        UI-->>Host: resolve {grant scope, optional feedback}
        Host->>Host: re-check policy/generation/digest, persist grant atomically
        Host-->>Loop: ConfirmationOutcome
        Loop->>Gate: final digest re-check before execute
        Gate-->>Loop: execute or re-suspend
    end
```

---

## 3. 规范化动作、摘要与授权

### 3.1 批准的动作等于执行的动作

三条不变量让审批绑定真正成立：

1. **每次改写后计算摘要。** `argument_digest` 取所有 hook 与 middleware 改写之后、最终校验通过的工具名与参数的规范 JSON（确定性键序）摘要。执行改写的 hook 必须重解析、复验并重评策略；审批记录绑定该摘要。
2. **执行前立刻复查。** 进入 `tool.execute` 之前，运行时会重新计算当前参数与名称的摘要。若与批准摘要不同，调用不会执行：重新走策略评估，仍需批准时针对新摘要发出新的确认挂起。这在不信任任何 middleware 的前提下堵住了批准后被改写的洞。
3. **身份由宿主盖章。** `origin`、`extension_generation`、`mode` 与执行身份都由宿主写入。模型参数、扩展载荷与客户端元数据不能提升会话、Agent、工具来源或权限身份。

### 3.2 授权作用域

审批记录的是 `Grant`，不只是决定：

```rust
pub struct ApprovalKey {
    pub tool_name: String,
    pub executable: Option<String>,         // resolved program identity for shell-like tools
    pub canonical_command: Option<Vec<String>>, // parsed argv prefix / full argv
    pub cwd: Option<PathBuf>,
    pub path_args: Vec<PathBuf>,            // resolved path parameters
    pub extension_generation: Option<u64>,
    pub policy_fingerprint: String,         // rules + mode + workspace config
}

pub enum GrantScope {
    Once,                                   // single-use; default for approvals
    Session { key: ApprovalKey },           // in-memory for the current session
    RuleAmendment { rule: RuleSpec },       // proposed narrow rule, validated before save
    Persistent { rule: RuleSpec, destination: RuleDestination },
    Deny { rule: Option<RuleSpec> },        // session or persistent deny
}

pub struct ApprovalGrant {
    pub id: GrantId,
    pub scope: GrantScope,
    pub single_use: bool,
    pub expires_at: Option<Instant>,
    pub provenance: GrantProvenance,        // user interaction, hook, host policy
}
```

授权规则：

- **不做静默的工具级兜底。** 只有能计算出精确作用域规则（精确命令前缀、精确解析后路径集合、精确 workdir）时才提供“始终允许”。对未标注工具或无法限定范围的参数，UI 只提供单次/会话拒绝选项。UI 展示将要保存的规则全文。
- **命令规则是解析后的规则。** Shell 命令按子命令拆分；复合命令生成逐子命令规则（数量有上限），绝不为整串复合命令生成一条规则。Shell 启动器前缀（`sh`、`bash`、`python -c`、`sudo`、`env`、`xargs` 等）禁止作为持久命令规则。
- **会话授权键精确**，类似 Codex 的执行审批缓存：环境、可执行文件、规范化命令、cwd、额外权限与策略指纹。会话授权存在于内存，UI 明确标识为会话级，绝不描述为持久授权。
- **持久化原子且单调。** 授权先持久化，再把交互标记为已解决；持久化失败则授权不存在，交互保持待处理或解决为拒绝。持久规则写入使用文件锁、合并与去重。权限回复只能增加限制或在现有策略内放行：删除 deny/ask 规则只能通过带来源的用户配置编辑完成，绝不能由审批回复完成。
- **单次消费。** `Once` 以及绑定单个操作的任何授权都带 `single_use`；操作 attempt 在执行开始时消费它，因此针对早先 attempt 的迟到回复不能授权重试后的操作。重试获得新的交互 id。

### 3.3 持久化挂起记录

`SuspensionRecord` 保存执行血缘、工具名、`argument_digest`、扩展 generation、结构化原因、建议规则、作用域选项、过期策略与操作 attempt。参数通过引用规范 assistant 工具调用来保存，不复制。记录只持久化崩溃安全恢复所需的最小事实；实时 waiter、取消句柄与秘密绝不进入持久存储、事件、`ExecutionEnvelope` 或 baggage。

待处理交互的展示载荷是有界投影：命令/argv、cwd、解析后目标、编辑 diff 摘要、原因与精确建议规则。宿主脱敏策略控制写入与发出的展示投影；同一策略限定载荷大小。

---

## 4. 策略评估

### 4.1 规则模型与优先级

规则带显式来源与决定：

```rust
pub enum RuleSource { Managed, Cli, User, Project, Session, Grant }
pub enum RuleDecision { Allow, Ask, Deny }
pub enum RuleDestination { Session, LocalSettings, ProjectSettings, UserSettings, Managed }
```

评估在所有适用来源上检查 **deny → ask → allow**；任何一个来源的 deny 都优先于另一个来源的 allow。同一决定内，先按来源优先级、再按确定性规则顺序取首个匹配。这取代当前的“首个匹配即胜”规则——后者会让靠前的宽泛 allow 遮蔽靠后的窄 deny。来自项目或会话来源的 `Allow` 规则需要项目信任；`Deny` 与 `Ask` 立即生效。Managed/CLI 的 deny 规则对提示回复不可变。

配置解析严格：规则结构拒绝未知字段，因此 `commandn="git *"` 这类拼写错误会在加载时失败，而不会把规则扩大为整个工具。

### 4.2 类型化匹配器

对 JSON 做一个通用子串/glob 匹配器不够。匹配器是类型化的：

| 匹配器 | 语义 |
| :--- | :--- |
| `tool` | 精确工具名或通配。 |
| `command_prefix` | 在解析后的命令上匹配 token 前缀，而不是原始字符串 glob。复合命令的所有子命令都必须匹配。 |
| `path` | 带显式锚点（默认 workspace 相对、`~/` 或绝对路径）并处理符号链接的路径 glob。 |
| `workdir` | 针对会话 workspace root 规范化后的 workdir glob。 |
| `argument_equals` / `argument_contains` | 标量/顶层参数匹配器，显式声明且文档标注为粗粒度。 |
| `domain` | 对声明了 host 参数或代理边界的工具匹配网络目的地。 |

路径与命令安全规则：

- **先解析再匹配。** 同时检查请求路径与其解析后的符号链接目标。允许需要两者都命中；拒绝在任一命中时生效。写入路径本身是符号链接时拒绝；通过符号链接父目录写入时按解析后位置检查。执行时在写入前立刻重新验证解析位置，绑定路径身份而不是信任早先的字符串。
- **命令解析保守。** 拆分 `&&`、`||`、`;`、`|`、`|&`、`&`、换行与子 shell 边界；剥离已知安全包装（`timeout`、`time`、`nice`、`nohup`、`stdbuf`、`command`、`builtin`）；未知包装、`find -exec/-delete`、`xargs`、无法解析或过长的命令一律 `Ask`。自动放行要求所有子命令都被允许。
- **Workspace root 永远存在。** 包括收窄后的子快照在内，每个策略快照都携带 workspace root，使父与子的相对路径规范化与越界升级行为一致。
- **注解是带保守默认的提示。** 选择注解驱动策略的工具缺失 `destructive_hint` 或 `open_world_hint` 时按保守处理；MCP 上报的 hint 与 `read_only_hint` 走同一信任 gate。`destructive_hint` 触发审批升级。`GuardedTool` 转发全部 trait 元数据并把拒绝映射为 `ErrorKind::Permission`。
- **受保护的权威承载路径。** 对 `.git`、hook/配置目录、MCP/扩展配置与权限策略文件的写入，除非显式 managed 规则或 `bypass` 允许，否则一律提示；普通 allow 规则绝不预先批准它们。

### 4.3 危险启发式与模式

危险命令启发式仍是建议性的提示削减，不是边界。模式是预设，不是权限绕过：

- `default`：未匹配的变更类调用询问；workspace 内只读调用放行。
- `accept-edits`：文件编辑工具与常见 workspace 文件系统命令放行；受保护路径、外部路径、符号链接逃逸写入与危险命令仍提示。
- `plan`：允许只读与计划目录写入；变更类工具拒绝；退出计划模式需要询问。Plan 状态是会话状态，跨恢复保留。
- `dont-ask`：需要提示的调用直接解决为拒绝，不弹窗。
- `bypass`：跳过提示，但 deny 规则、受保护路径规则与宿主上限仍然生效。
- `auto` *（Deferred / 后续规划）*：先确定性规则，后有限自动审查；见第 7.3 节。

`loom-coding-agent` 的目标默认 `permission_mode` 为 `default`：workspace 内只读调用放行，变更类工具与 shell 命令提示。`bypass` 是显式 opt-in 配置或 CLI flag（仍会强制执行 `deny` 规则、受保护路径与宿主上限）。harness crate 不定义默认权限模式。

---

## 5. 宿主审批服务、权威与持久化

### 5.1 服务契约

审批与用户输入是执行服务，符合[执行上下文架构第 6 节](execution-context.md)。服务接收执行身份、取消与 deadline，持有待处理状态，并且是唯一能解决挂起的权威。宿主实现位于 `loom-runtime` 与 `loom-app-server`；`loom-core` 只拥有契约。

- `PermissionPolicy::evaluate` 接收带上下文的请求并返回纯决定。
- 核心边界处不再由 `PermissionBroker` 内联等待；审批挂起由宿主审批服务解决并返回 `ConfirmationOutcome`。
- 解决请求按权威身份寻址：session、invocation、operation、attempt、interaction/grant id。`interaction/resolve` 不再扫描所有已加载 runtime；没有匹配待处理操作的请求以需要重同步的状态 fail closed。
- 跨连接读取绝不解决另一个实时连接的待处理交互。陈旧性由“没有活跃拥有 invocation”（例如进程重启后）判定，而不是由任何连接加载会话判定。

### 5.2 并发、重放与超时

- **每个会话/资源键只显示一个提示，其余排队。** 共享作用域键与策略指纹的相同请求合并；解决后的授权满足排队中的 waiter。请求按源顺序 FIFO 展示。
- **待处理请求可重放。** 重连按序收到待处理交互；外部解决时发出解决通知，客户端据此关闭或重同步，而不是自行编造决定。收到 `Unknown`/`AlreadyResolved` 的客户端重同步待处理快照，而不是关闭 modal 留下本地悬挂状态。
- **超时与取消。** 宿主可设置审批截止时间（以挂起过期时间传播）；到期时挂起解决为 `TimedOut`。Invocation 取消把未解决挂起解决为 `Cancelled`。两者都不报告为普通拒绝。
- **每个 attempt 使用新 id。** 针对早先 attempt 的迟到客户端回复绝不授权重试后的操作。

### 5.3 审计与可观测性

审批决定发出仅含元数据的结构化事件：execution ref/frame、工具身份、`argument_digest`、命中的规则或策略原因、决定、决定来源（`Policy`、`Hook`、`User`、`AutoReviewer`、`Config`）、作用域、过期时间与后续执行结果。秘密与完整参数载荷被排除；瞬态提示默认不重新投影进模型消息。审计事件是一等宿主事件，不是日志行。

---

## 6. 交互界面、报文协议与 Hooks

### 6.1 规范 `PROTOCOL_VERSION = 1` 报文字段（原地修订）

在未发布的 `0.1.0` 策略下，`PROTOCOL_VERSION` 保持 `1`，并直接原地修订为一等必填权威字段（不使用可选字段变通方案）：

- `SessionEventParams` 携带必填的 `execution` 与 `frame` 关联字段。
- `InteractionPending` 与待处理交互快照携带必填的 `execution`、`frame`、`session_id`、`invocation_id`、`operation_id`、`attempt`、`argument_digest`、结构化 `reason`、`suggestions`（精确规则文本与目的地）、`scope_options` 与 `remaining_timeout_ms`。
- `InteractionResolveParams` 要求权威的 `session_id`、`invocation_id`、`operation_id` 与 `attempt`；服务端对照权威待处理状态校验，移除跨运行时广播扫描，并在不匹配时 fail closed。
- `docs/protocol/schema.json` 从代码重新生成，并在 CI 中检查零漂移。

审批决定、权限快照与完整参数绝不进入 `ExecutionEnvelope` 或 baggage。

### 6.2 提示框展示什么

提示框由规范化动作与宿主计算的原因渲染，不来自模型文本：

- 工具名、来源以及所属会话/Agent（子 Agent 审批带血缘）。
- 规范化命令或 argv、cwd 与解析后的目标路径。
- 文件编辑的有界 diff 摘要。
- 结构化原因：命中哪条规则、危险命令细节、workspace 外 workdir、受保护路径、hook ask 或工具请求。
- 对每个“会话允许/持久允许”选项：精确规则文本、目的地，以及它是会话级还是持久化的。
- 长度有界，不解释 Markdown/HTML，不允许不受信任的尾部内容把危险内容挤出屏幕。

拒绝可接受可选反馈文本，该文本成为模型可见的拒绝原因。只有配置为进程外审批的宿主才提供 `Deferred`。

### 6.3 前端

- **TUI**：单个 modal 加队列；modal 保持打开直到 RPC 解决；`Unknown`/`AlreadyResolved` 触发待处理快照重同步；只有服务端提供了合法作用域建议时才映射到 `Approved`/`ApprovedAlways`；长载荷打开全屏查看。
- **REPL**：展示完整参数（不截断）、原因与作用域预览；支持带反馈拒绝。
- **ACP**：只有服务端具备持久授权能力时才声明 `allow_always`；`reject_always` 要么按声明持久化/记录拒绝，要么从提供的选项中移除。不支持的用户输入仍 fail closed。
- **Headless**：没有审批 broker 就意味着需要提示的调用默认解决为拒绝；显式 allow 规则、hook 决定或宿主回调可以批准。

### 6.4 Hooks 与扩展

Hooks 使用 [Hooks 架构](hooks.md)的类型化 gate 决定：`Allow`、`Rewrite`、`DenyToModel`、`Ask`、`AbortRun`。Hook `Allow` 不能覆盖策略 `Deny` 或 `Ask`；hook `Deny` 胜出；hook 失败 fail closed。`Ask`（包括 `model.request` 返回 `Ask` 时）产生 `SuspensionRequest::ConfirmationRequired` 挂起，而不是终止 run，且在没有可用审批 broker 时 fail closed。`Rewrite` 重解析、复验、重算摘要并重评策略；审批绑定改写后的动作。

扩展服务回调与工具主体携带按调用 ABI 上下文与不透明 call lease，绑定 `(extension_id, generation, session_id, invocation_id, operation_id)`。确认回调复查能力与 generation；过期 generation fail closed。非工具特权动作——命令执行、扩展 RPC 方法、MCP 配置变更——携带自己的执行身份经同一权限服务，而不是绕过策略。

---

## 7. 子 Agent、外部宿主隔离边界与自动审查

### 7.1 子 Agent 派生

[执行上下文架构第 10 节](execution-context.md)定义 `ChildExecutionSpec`。就审批而言：

- 子 Agent 的审批、UI 与用户输入服务**默认拒绝**；宿主可显式授予子作用域审批 broker，把请求路由到面向父级的审批流程并附带子血缘。
- 授权非传递：孙 Agent 只得到子 Agent 显式授予的内容。
- 子权限快照携带 workspace root、收窄后的策略、plan 状态与扩展 generation。
- 子执行使用真实 session id；根关联存在于血缘字段，绝不通过重写 `session_id` 实现。
- 未被授予 broker 的子 Agent 遇到 `Ask` 时以带原因的结构化拒绝解决，而不是无解释的 `approval required` 错误。

### 7.2 外部宿主隔离边界（不在范围内）

OS、容器与 VM 沙箱**不**存在于 `loom-harness` 内。本仓库不包含 `loom-sandbox` crate、不包含 `SandboxPolicy` 或 `SandboxBackend` 契约，也不包含任何平台沙箱后端（Seatbelt、Landlock、bubblewrap、容器或 VM）。

- 需要 OS 级隔离的外部宿主应在 `loom-harness` 之外自行施加：包裹可注入的执行缝（`ShellBackend`、`TaskBackend`、自定义工具包装器及进程外 RPC runner），或在外部容器/VM 内运行宿主。
- 审批提示与策略规则是 **UX 与策略控制，不是 OS 安全边界**。宿主与前端必须如实声明这一点，不得将经过策略检查的执行表述为已沙箱化执行。

### 7.3 可选自动审查 *（Deferred / 后续规划）*

> 状态：**Deferred / 后续规划**（位于[系统优化计划第 6 节](system-optimization-plan.md)的 Phase 0–6 范围之外）。

宿主后续可能会用有界自动审查替代部分显式提示（Codex Guardian / Claude Code auto-mode 形态）：它只看用户消息与规范化动作，不看 assistant 文本或工具输出；返回带原因的决定；超时与错误 fail closed；连续或累计拒绝升级到人；它绝不被视为 OS 隔离边界，也绝不满足宿主声明的仅限真人检查点。审批模型的决策来源在审计事件中记录为 `AutoReviewer`。

---

## 8. Crate 责任与二级宿主可组合性

| 层 / Crate | 负责范围 | 二级宿主控制 |
| :--- | :--- | :--- |
| `loom-core` | 带执行身份/摘要/原因的 `PermissionRequest`、`SuspensionRequest::ConfirmationRequired`、`ExecutionEffects.suspension`、`ToolContext::request_confirmation`、`PermissionDecision`、摘要、确认结果与授权契约、preflight/批次挂起语义 | 注入策略、审批服务端口与上下文工厂；无 I/O 或应用假设 |
| `loom-policy` | 带来源与 `deny > ask > allow` 的规则引擎、类型化匹配器（`command_prefix`、路径锚点 + 符号链接解析、workdir）、危险命令启发式、作用域化“始终允许”规则生成、受保护路径集合、收窄 | 替换规则集或引擎；提供全允许或全拒绝实现即可禁用策略 |
| `loom-runtime` | 审批服务门面、会话授权、`SuspensionRecord` 与恢复、持久授权写入、审计事件、载荷脱敏、分层配置验证 | 替换/禁用审批服务与授权存储；全部通过运行时配置可选 |
| `loom-session` | 引用规范工具调用的持久化挂起/已解决条目；跨分支重放 | 选择存储实现；不需要时可省略持久挂起存储 |
| `loom-app-server` | 作为挂起解决者的 `ProtocolPermissionBroker`、按 session/invocation/operation 的权威解析、待处理重放与已解决通知、超时、诚实的能力声明 | 替换自定义后端；自定义 recorder/授权存储；审批服务禁用开关 |
| `loom-protocol` / `loom-app-client` | 原地修订的 `PROTOCOL_VERSION = 1` 必填 `execution`/`frame`/digest/reason/suggestion/scope/timeout 字段；重新生成的 `docs/protocol/schema.json`；类型化待处理/解决客户端；重同步处理 | 自定义客户端或方法注册表 |
| `loom-tui` / `loom-acp` | 排队、重同步、全屏载荷、拒绝反馈、作用域预览、ACP `reject_always`/`allow_always` 诚实性 | 前端只依赖 protocol/client；不依赖 core 或 coding-agent |
| `loom-ext` / `loom-ext-host` / `loom-script` / `loom-ext-rpc` | 按调用上下文与 call lease、类型化 `ToolGate`、确认回调的 generation/能力检查、完整注解暴露 | 自定义适配器或宿主；禁用扩展也不丢失审批不变量 |
| `loom-subagent` | `ChildExecutionSpec` 的审批/UI/输入默认拒绝、显式子 broker 授权、非传递性、workspace root 快照、不重写根会话 | 替换子派生策略或授权；禁用子 Agent 审批通道 |
| `loom-coding-agent` | 参考宿主：`permission_mode = default`、规则默认值、受保护路径、plan 模式 overlay、TUI/REPL 文案 | 绝不作为 harness 依赖 |
| `loom-testing` / `loom-secondary-host` / `loom-embed` | 离线审批模拟器、并发/重放夹具、二级宿主启用/替换/禁用证明 | 证明每条 seam 在无 `loom-coding-agent` 时可用 |

---

## 9. 实施顺序与验证

实施沿用执行上下文的 crate 顺序，避免审批成为独立岛屿：

1. **核心契约**（`loom-core`）：权限请求中的执行身份/帧、规范化摘要与执行前复查、`SuspensionRequest::ConfirmationRequired`、`ExecutionEffects.suspension`、`ToolContext::request_confirmation`、批次挂起/聚合、`Cancelled`/`TimedOut` 结果、授权契约、原因传播、`GuardedTool` 元数据保真。
2. **运行时与持久化**（`loom-runtime`、`loom-session`）：严格规则配置解析、workspace root 贯穿快照、`SuspensionRecord` 与恢复重检（替代一律陈旧拒绝）、会话/持久授权键与原子单调写入、多连接安全的待处理所有权、plan 状态持久、载荷脱敏、审计事件。
3. **扩展与 hooks**（`loom-ext`、`loom-ext-host`、`loom-script`、`loom-ext-rpc`）：按调用上下文/lease、类型化 gate 改写重审批、完整注解暴露、非工具特权动作纳管。
4. **协议与客户端**（`loom-protocol`、`loom-app-server`、`loom-app-client`、`loom-tui`、`loom-acp`、coding REPL/headless）：原地修订的 `PROTOCOL_VERSION = 1` 必填关联/审批字段、重新生成的 `docs/protocol/schema.json`、权威解析、待处理重放/已解决通知/超时、TUI 队列/重同步/作用域预览/拒绝反馈、ACP 诚实性、REPL 完整展示。
5. **子 Agent**（`loom-subagent`）：`ChildExecutionSpec`、服务默认拒绝、显式 broker 授权、血缘。
6. **参考宿主策略与二级宿主证明**：`loom-coding-agent` 默认 `permission_mode = default`，受保护路径/始终允许行为与新规则引擎对齐；端到端二级宿主启用/替换/禁用证明。

验证对应[执行上下文架构第 14 节](execution-context.md)，并覆盖审批专项用例：

- **核心契约测试**：从 preflight 到权限、middleware、工具主体、after-hook 与发出事件观察到同一 invocation/operation 身份；审批后 middleware 改写参数触发摘要不符、重评策略与新挂起；并行批次聚合挂起、完成兄弟只提交一次、丢弃挂起 overlay、全部解决前不发模型调用；取消产生配对 `Cancelled` 结果。
- **规则与作用域测试**：跨来源 deny 优先于 allow、未知字段拒绝、workdir 升级不被记忆审批绕过、子快照携带 workspace root、符号链接逃逸与绝对/相对路径匹配、复合命令子规则与禁止启动器前缀、不做工具级“始终允许”兜底。
- **授权与恢复测试**：原子持久化顺序（recorder 失败不留下授权且 pending 不变）、会话与持久语义、单调更新（回复不能删除 deny）、单次消费、崩溃/恢复重检策略与扩展 generation、第二个连接读取不杀实时审批、超时与取消区分。
- **报文与客户端测试**：规范 `PROTOCOL_VERSION = 1` 必填字段与 `docs/protocol/schema.json` 一致；重连后重放；`Unknown`/`AlreadyResolved` 重同步；迟到回复被拒绝；ACP `reject_always` 行为；headless fail closed。
- **子 Agent 与二级宿主测试**：子默认拒绝、显式子 broker 授权、孙非传递性、未授予 broker 时结构化拒绝；二级宿主替换/禁用策略、审批服务与授权存储；无 coding-agent 依赖且 harness crate 无 coding-agent 假设。

---

## 10. 刻意的设计取舍

1. **挂起优先于内联等待。** Preflight 不再阻塞在 broker 上；批次必须携带挂起、持久记录与恢复 attempt。代价是循环与持久化复杂度；收益是崩溃安全恢复、并行进度以及跨审批边界一致的单一身份。
2. **摘要绑定与复查优先于信任改写顺序。** 在执行前计算并复查规范化摘要多付一次哈希与一轮 gate 检查；它消除了静态审查无法完全阻止的“批准动作与执行动作分叉”问题类。
3. **带来源的 deny 优先评估优先于首个匹配的简单性。** 增加规则来源与优先级会改变部分既有规则结果（尤其是宽 allow 遮蔽窄 deny 的情况）。迁移是显式且有记录的；收益是可预测的安全策略。
4. **作用域授权优先于工具级便利。** 没有精确规则时拒绝提供“始终允许”会对少数工具多一次提示；它避免一次按键永久授权任意参数。
5. **权威解析优先于广播扫描。** 解析要求 session/invocation/operation 身份，可能拒绝畸形的旧客户端；它阻止跨会话越权，并使多连接行为确定。
6. **OS 沙箱不在 `loom-harness` 范围内。** OS/容器/VM 隔离严格归属外部宿主，由外部宿主包裹可注入执行缝（`ShellBackend`、`TaskBackend`、自定义工具包装器、RPC 进程隔离）。代价是 `loom-harness` 不内置沙箱，因此宿主必须如实声明审批提示与策略规则是 UX 和策略控制，而非 OS 隔离边界。
7. **未发布 `0.1.0` 期间原地干净修订 `PROTOCOL_VERSION = 1`。** 直接将 `PROTOCOL_VERSION = 1` 修订为一等必填权威字段，既避免人为升版本号，也避免把关联字段、摘要与审批作用域藏在可选附加载荷里带来的安全风险。

---

## 参考资料

- [Claude Code permissions](https://code.claude.com/docs/en/permissions)
- [Claude Code permission modes](https://code.claude.com/docs/en/permission-modes)
- [Claude Code hooks reference](https://code.claude.com/docs/en/hooks)
- [Claude Code Bash sandboxing](https://code.claude.com/docs/en/sandboxing)
- [Claude Code security](https://code.claude.com/docs/en/security)
- [Beyond permission prompts: making Claude Code more secure and autonomous](https://claude.com/blog/beyond-permission-prompts-making-claude-code-more-secure-and-autonomous)
- [Making Claude Code safer with sandboxing](https://www.anthropic.com/research/claude-code-sandboxing)
- [How we contain Claude across products](https://www.anthropic.com/research/how-we-contain-claude)
- [How we built Claude Code auto mode](https://www.anthropic.com/research/claude-code-auto-mode)
- [OpenAI Codex approvals source](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/approvals.rs)
- [OpenAI Codex exec policy source](https://github.com/openai/codex/blob/main/codex-rs/core/src/exec_policy.rs)
- [OpenAI Codex sandboxing](https://learn.chatgpt.com/docs/sandboxing)
- [OpenAI Codex agent approvals and security](https://learn.chatgpt.com/docs/agent-approvals-security)
- [Checkmarx: HITL dialog forging](https://checkmarx.com/zero-post/turning-ai-safeguards-into-weapons-with-hitl-dialog-forging/)
- [Adversa: symlink hijack in approval prompts](https://adversa.ai/blog/the-approval-prompt-is-lying-to-you-symlink-rce-in-five-ai-coding-agents-claude-code-cursor-antigravity-copilot-grok-build/)
- [From Approval to Abuse: privilege escalation attacks on harness-protected coding agents](https://arxiv.org/abs/2610.22987)
- [When Answering Is Administering: permission replies that rewrite coding-agent policy](https://arxiv.org/abs/2611.32195)
- [Simon Willison: the lethal trifecta for AI agents](https://simonwillison.net/2025/Jun/16/the-lethal-trifecta/)
