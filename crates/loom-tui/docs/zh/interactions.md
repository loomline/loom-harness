# 交互、模态框与快捷键

[English](./../en/interactions.md) · [返回 README](../../README.zh-CN.md)

本文记录 `loom-tui` 的输入工效、排队与 Steer 输入、阻塞交互、只读浮层/检视器、多标签导航、默认快捷键与本地 `/` 命令。

## 输入工效

- **`Ctrl+C` 四级阶梯**：按严格优先级依次处理，避免误触退出：
  1. 若存在转录选区：复制选区内容并清除选区。
  2. 若输入框非空或存在待发送附件：清空草稿、附件及活跃补全/搜索状态。
  3. 若当前 turn 正在运行：请求取消当前 turn（显示 `cancelling turn...`）。
  4. 空闲且无草稿时：进入退出待确认状态（`QUIT_ARM_TIMEOUT = 2s`）；2 秒内再次按 `Ctrl+C` 退出，超时自动解除。
- **`Ctrl+R` 历史反搜**：打开 `HistorySearchState`，在底部栏显示 `reverse-i-search: <query> [cur/total] <preview>`。保存当前草稿 atoms 与光标；`Ctrl+R` / `↑` 切换更早匹配，`↓` 切换更新匹配，`Enter` 接受，`Esc` / `Ctrl+C` 取消并还原草稿。
- **`PasteBurst` 防误提交**：针对剥离 bracketed-paste 标记（`\x1b[200~`..`\x1b[201~`）的终端，当可打印字符间隔 `< 15ms`（`PASTE_BURST_CHAR_INTERVAL`）且连续达到 3 个字符（`PASTE_BURST_MIN_CHARS`）时，后续快速到达的 `Enter`/`Tab` 会缓冲为字面换行或制表符，并在空闲 `30ms`（`PASTE_BURST_FLUSH_TIMEOUT`）后刷新：
  - 单行快速粘贴后紧跟 `Enter` 时，会将其保留为提交动作（`FlushPasteThenKey`），避免无意义的尾部换行。
  - 多行粘贴中的 `Enter` 转换为 `\n`，不会触发误提交。
- **拖放文件自动附加**：`detect_dropped_file_path` 识别粘贴内容中的单个未引用或引号包裹的常规文件路径，自动附加为附件 chip。多行文本、目录或不存在的路径按普通文本粘贴处理。
- **`Ctrl+V` 剪贴板图片粘贴**：通过注入的 `ClipboardProvider` 读取 PNG 图片并创建待发送附件 chip；超过 `MAX_ATTACHMENT_BYTES` 时提示错误。
- **单附件删除**：按 `Alt+Backspace` 移除最后一个待发送附件 chip。
- **Vim 模式**：按 `Alt+V` 或执行 `/vim`（`/vim on|off`）切换 Normal / Insert / Visual / VisualLine 模式，Footer 以 `High` 优先级显示当前 Vim 模式。
- **外部 `$EDITOR`**：按 `Ctrl+G` 暂离终端并调用 `$VISUAL` / `$EDITOR` 编辑输入框内容，退出后回填并恢复终端状态。
- **空输入框 `?` 快捷键浮层**：在输入框为空、无模态框且未处于搜索/反搜状态时，直接按 `?` 打开分类帮助浮层（也可使用 `Ctrl+?`、`Ctrl+/`、`F1` 或 `/help`）。

## 排队与 Steer 输入

当 turn 正在运行时提交输入：

- `Enter`（`Action::Submit`）按 steer 语义发送。
- `Alt+Enter`（`Action::FollowUp`）作为 follow-up 排队。
- 输入框上方自动显示排队预览区（`view/queued_inputs.rs`）：常规高度最多展示 3 条（`MAX_VISIBLE_ITEMS = 3`），标注 `[steer]` 或 `[follow-up]` 与附件数；终端高度 `< 14` 行（`SHORT_TERMINAL_THRESHOLD`）时折叠为单行汇总。
- 按 `Alt+Up` 或执行 `/dequeue` 调用 `session/dequeue_input` 取出最后一条排队输入并还原到输入框（若输入框已有新内容则保留并拼接，不会覆盖草稿）。

## 阻塞交互

### Approval 审批对话框

- **1 秒防误触保护**：当审批模态框在用户刚进行输入后立即弹出时，会武装 `APPROVAL_IDLE_GUARD = 1s`，期间忽略确认按键，防止正在打字的 `Enter` 误批准工具调用。
- **可选 `GrantScope`**：依据宿主 `approval_recorder` 能力及是否为子审批动态筛选范围选项（`Once`、`Session { key }`、`RuleAmendment`、`Persistent`、`Deny`）。不支持持久化授权时自动退化为三态选项（`Approve` / `ApproveAlways` / `Deny`）。
- **子审批快捷键**：
  - `p`：在审批窗口旁切换预览侧栏（查看子会话上下文）。
  - `m`：暂缓最小化当前子审批（提示 `approval minimized — press a in agent strip to review`），可在代理条或按 `Alt+A` 随时召回。
- **高风险模式警示**：当当前权限模式描述符声明 `PermissionModeRisk::High` 时，输入框边框染为 `theme.error` 并显示 `! <label> · high risk`。

### AskUser 提问对话框

- **数字快捷键**：浏览选项时直接按 `[1]`–`[9]`（单选直接提交，多选切换对应选项并高亮）。
- **`"Other"` 自由输入**：列表末尾提供 `"Other"` 行，确认后焦点切入多行自由文本编辑器。
- **多选（`multi_select`）**：使用 `Space` 切换勾选状态，`Enter` 提交全部已选项（及可选自由文本）。
- **多题向导（`AskUserWizard`）**：当 `questions` 非空时分步引导作答，并在末尾提供 Review 确认页，提交结构化 JSON `{ "answers": [...] }`。
- **中断草稿保留**：若提问模态框被其他事件关闭或中断，当前草稿会保存在状态中（`preserve_ask_user_draft`），并在提交完成后清理（`clear_ask_user_draft`）。

## Fullscreen 居中只读浮层与检视器

居中模态框最大外宽为 `MAX_MODAL_WIDTH = 80` 列（留出 2 列左右边距，最小 20 列）：

- **`Info` 模态框**：通用只读文本与信息展示，支持 `↑`/`↓` 与 `PgUp`/`PgDn` 滚动。
- **`Artifacts` 检视器**：支持列表浏览、语法高亮 / Markdown 预览、`PgUp`/`PgDn` 翻页、`m` 加载更多内容、`y` 复制当前预览、`r` 刷新列表。
- **`Board` 协作面板**：支持多板切换、帖子搜索、按发送者/提及过滤、邻接图浏览（`g` 返回列表）与 Markdown 帖子阅读/回复。
- **`Agents | Tasks` 检视器 + `AgentStrip` + `SidePanel`**：
  - `Alt+K` 或 `/tasks` 打开后台任务视图（支持向任务发送 stdin）。
  - `F9` 聚焦底部 `AgentStrip`；`Alt+O` 切换右侧只读 `SidePanel`；`Shift+Alt+O` 将侧边面板提升为独立标签页。
- **`/diagnostics` 诊断中心与结构化错误卡片**：按 `MCP`、`Extension`、`Resource`、`Model`、`Runtime` 顺序分组聚合去重诊断，实时随快照刷新并同步计数；Footer 以 `High` 优先级显示 `⚠ N`。别名 `/warnings`。
- **`/theme` 实时预览**：`↑`/`↓` 切换候选主题时实时预览效果；`Enter` 确认并标记偏好脏写，`Esc` 取消并回退到打开前的原始主题。
- **`/model` 选择器**：支持过滤、展示价格与模型能力标签。
- **`TreePicker` 会话树**：单子节点线性链与父节点保持同一缩进列，仅在发生分支（多子节点）时增加树形连接线与缩进，避免深层对话把标签挤出屏幕；支持过滤搜索。
- **`SessionPicker`（`/resume`）**：支持按父子谱系展示、过滤、新建、恢复、重命名与确认删除。若服务端下发 `PickSession` 命令动作且未占用 `resume`，客户端会自动为其附加 `/resume` 别名。

## 多标签与导航

- **标签切换与创建**：`Ctrl+N` 新建标签，`Alt+←` / `Alt+→` 前后切换，`Alt+1`–`Alt+9` 直达指定标签，也支持鼠标点击标签栏。
- **后台状态徽章**：后台标签存在未读输出、错误或待处理子审批时显示状态徽章提示。
- **防误关保护**：按 `Alt+W` 关闭当前标签时，若会话正在运行，会弹出 `CloseTabChoice` 确认框：可选择“取消运行并关闭”或“保持后台运行并关闭标签”。
- **语义跳转（选择模式 / 分页器）**：
  - `[` / `]`：跳转到上一条 / 下一条用户提示词单元。
  - `{` / `}`：跳转到上一条 / 下一条错误单元（选择模式）。
  - `g` / `G`：跳转到顶部 / 底部；`v` 切换选区锚点；`y` 复制；`q` 作为 Markdown 引用插入输入框。
- **鼠标滚轮加速**：基础滚动步长为 `WHEEL_SCROLL_ROWS = 3` 行；在 `120ms`（`WHEEL_ACCEL_WINDOW`）内连续同向滚动时逐步加速，最高 `WHEEL_SCROLL_MAX_ROWS = 12` 行；列表/选择器类模态框保持逐项步进。

## 默认快捷键表

键位解析按 `Modal > Palette > Search > Vim > Composer > Transcript > Global` 顺序查找（`Context::RESOLUTION_ORDER`），支持显式 `Unbind` 墓碑阻止向下穿透。扩展下发的 `ExtensionKeybindingHint` 仅在 `Global` 兜底咨询，永不覆盖内置/用户绑定或受保护导航键。

| 上下文 | 按键 | 动作 |
|---|---|---|
| Global | `Esc` | 取消当前 turn 或关闭对话框 |
| Global | `Ctrl+C` | 四级阶梯：复制选区 / 清空输入 / 取消运行 / 双击退出 |
| Global | `Ctrl+D` | 退出应用 |
| Global | `Ctrl+O` | 全局切换工具输出展开/折叠 |
| Global | `Alt+E` | 切换当前聚焦或最新可折叠块 |
| Global | `Alt+I` | 查看被截断的工具输出 artifact |
| Global | `Ctrl+T` | 全局切换思考块显隐 |
| Global | `Alt+T` | 打开全屏转录查看器 |
| Global | `Ctrl+Z` | 输入框非空时撤销；为空时挂起进程（`SIGTSTP`） |
| Global | `Ctrl+?` / `Ctrl+/` / `F1` | 打开帮助（空输入框下 `?` 同样生效） |
| Global | `Alt+O` | 切换右侧只读侧边面板 |
| Global | `Shift+Alt+O` | 将侧边面板提升为独立标签页 |
| Global | `Alt+A` | 跳转到待处理的子审批 |
| Global | `Alt+K` | 打开后台任务检视器 |
| Global | `F9` | 聚焦底部代理条（AgentStrip） |
| Global | `Ctrl+F` | 在转录中搜索 |
| Global | `Ctrl+N` | 在当前连接新建标签页 |
| Global | `Alt+W` | 关闭当前标签页（运行中弹确认框） |
| Global | `Alt+←` / `Alt+→` | 切换上一 / 下一标签页 |
| Global | `Alt+1`–`Alt+9` | 切换到第 1–9 个标签页 |
| Composer | `Enter` | 提交输入（运行中为 steer） |
| Composer | `Alt+Enter` | 运行中作为 follow-up 排队 |
| Composer | `Shift+Enter` / `Ctrl+J` | 插入换行 |
| Composer | `↑` / `↓` | 历史前后翻阅（多行时移动光标） |
| Composer | `Alt+Up` | 取出最后一条排队输入回到输入框 |
| Composer | `Ctrl+R` | 增量反向搜索历史 |
| Composer | `Alt+Backspace` | 移除最后一个待发送附件 |
| Composer | `Ctrl+V` | 粘贴剪贴板图片为附件 |
| Composer | `Tab` | 补全斜杠命令 / 文件路径 |
| Composer | `Alt+V` | 切换 Vim 模式 |
| Composer | `Ctrl+G` | 使用 `$VISUAL`/`$EDITOR` 外部编辑 |
| Transcript | `PageUp` / `PageDown` | 向上 / 向下翻页 |
| Transcript | `Home` / `End` | 光标移至首/尾；输入为空时滚动到顶部/底部 |
| Transcript | `F2` | 进入键盘选择模式（Fullscreen） |
| Transcript | `F4` | 复制当前选区（Fullscreen） |
| Search | `Enter` / `↓` | 下一匹配 |
| Search | `Shift+Enter` / `Shift+Tab` / `↑` | 上一匹配 |
| Palette | `↑` / `↓` | 移动候选 |
| Palette | `Tab` / `Enter` / `Ctrl+Enter` | 接受补全 |
| Palette | `Esc` | 关闭补全面板 |
| Modal | `Esc` / `Ctrl+C` | 关闭或取消 |
| Modal | `Enter` / `Alt+Enter` | 确认 / 换行 |
| Modal | `↑` / `↓` / `←` / `→` | 导航与选项切换 |
| Modal | `Tab` / `Shift+Tab` | 焦点/选项前后切换 |
| Modal | `PageUp` / `PageDown` / `Home` / `End` | 滚动模态内容 |

## 本地 `/` 命令表

以下为客户端内置本地 UI 控制命令（`slash.rs::builtin_commands`）。所有领域业务命令均由服务端通过 `command/list` 下发并合并。

| 命令 | 别名 | 说明 |
|---|---|---|
| `/display` | — | 查看或切换终端模式（`fullscreen` / `inline`）及 `reflow off|nonmux|always` |
| `/transcript` | — | 打开展开的完整转录查看器 |
| `/keymap` | — | 显示当前生效的键位绑定表 |
| `/vim` | — | 切换 Vim 编辑模式（可选参数 `on` / `off`） |
| `/verbose` | — | 切换紧凑/详细视图（同时控制思考与工具输出展开） |
| `/reveal` | — | 设置流式输出展示模式（`smooth` / `instant`） |
| `/diff` | — | 设置 Diff 布局模式（`auto` / `unified` / `split`） |
| `/theme` | — | 打开主题实时预览与切换器 |
| `/dequeue` | — | 将最后一条排队输入还原到输入框 |
| `/tasks` | — | 打开后台任务检视器 |
| `/diagnostics` | `/warnings` | 查看分组诊断中心（MCP、扩展、资源、模型与运行时） |
| `/help` | — | 显示分类快捷键与命令帮助 |
| `/quit` | — | 退出应用 |
