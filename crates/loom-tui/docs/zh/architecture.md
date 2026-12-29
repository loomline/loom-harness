# 架构与渲染管线

[English](./../en/architecture.md) · [返回 README](../../README.zh-CN.md)

本文说明 `loom-tui` 从事件流入到终端字节输出的完整渲染管线，以及双模式切换、转录缓存、活动分组、Diff 与 Footer 布局的核心不变量。

## 数据流架构

```mermaid
flowchart LR
    Client["AppClient + EventStream"] --> Loop["run_shell_loop (16ms 帧合并 / 100ms tick)"]
    Loop --> State["AppState + Transcript (Cell 列表)"]
    State --> Scene["view::compose -> Scene"]
    Scene -->|"Fullscreen / 临时分页"| Ratatui["ratatui diff 渲染"]
    Scene -->|"Inline"| Inline["InlineRenderer (scrollback 前缀提交 + live 区)"]
    Ratatui --> Arbiter["TerminalOutput (DEC 2026 同步帧仲裁)"]
    Inline --> Arbiter
    Arbiter --> Term["终端 (stdout)"]
```

- `FrameCoalescer` 按 `FRAME_INTERVAL`（16 ms）合并高频流式事件，避免逐 token 全屏重绘；`TICK_INTERVAL`（100 ms）驱动 spinner、经过时长、toast TTL 过期与 `PasteBurst` 超时刷新。
- `Scene` 由 `view::compose` 纯函数构建，集中计算标签栏、转录视口、排队输入区、编辑器相邻插槽、附件行、输入框、代理条（AgentStrip）、侧边面板（SidePanel）、Footer 与覆盖模态框的几何矩形。
- 所有帧字节与控制序列（OSC 52、通知、光标显隐、原始控制序列）都必须经过 `TerminalOutput` 串行写出，禁止在帧绘制期间插入控制序列。

## 双渲染模式

`loom-tui` 支持两种主模式，可在运行期通过 `/display fullscreen|inline` 动态切换，且共享同一份 `AppState` 与 `Transcript`。

| 特性 | Fullscreen | Inline |
|---|---|---|
| 屏幕缓冲 | 备用屏幕（`CSI ? 1049 h`） | 主屏幕（保留原生 scrollback） |
| 渲染方式 | `ratatui` diff + DEC 2026 | 定稿前缀提交至 scrollback + 底部 live 区增量重绘 |
| 滚动与选区 | 应用托管滚动、鼠标捕获、Cell 坐标选区 | 终端原生滚动与原生文本选择 |
| 宽度变更重排 | 直接按新宽度重绘视口 | 可选 `InlineReflowMode`（`Off` / `NonMux` / `Always`） |
| 全屏检视器 | 原生居中浮层 | `Alt+T` 临时切入备用屏幕转录查看器，退出后恢复 Inline |
| 内联欢迎图片 | 支持 Kitty / iTerm2 | 禁用（避免图片残留在 scrollback 中） |

### InlineReflowMode

控制终端宽度变化时是否清空并按新宽度重新输出已提交的 Inline scrollback：

- `Off`（默认）：永不清空重发已提交历史。
- `NonMux`：仅在未运行于 tmux / screen / zellij 复用器内时重排。
- `Always`：任何环境下宽度变化都重排。

通过 `/display reflow off|nonmux|always` 切换并可持久化至 `UiPreferencesStore`。

## 转录 Cell 模型与视口懒渲染

`Transcript` 以有序 `Vec<Cell>` 存储对话、工具调用、活动组、摘要、自定义条目、子会话卡片、通知、声明式渲染描述符与结构化错误卡片。

为避免长会话拖动或流式输出时造成 CPU 与内存尖峰，`transcript/render.rs` 使用三项阈值策略：

- **懒渲染启用阈值**：`LAZY_RENDER_THRESHOLD = 64`。当 cell 数量 `> 64` 时，不再全量渲染所有 cell，仅渲染可见窗口以及上下各 `VIEWPORT_BUFFER_SCREENS = 2` 个视口高度的缓冲区。
- **离屏缓存回收上限**：`MAX_CACHED_CELLS = 128`。启用懒渲染且缓存 cell 总数超过 128 时，回收最远的离屏缓存行，保留活跃可见区与缓冲区命中率。
- **锚点补偿（`top_delta`）**：当用户向上翻阅历史（非跟随底部）且上方或可见区内某个 cell 因折叠切换、宽度变化或懒加载首次渲染而高度变化时，渲染器累计高度差 `top_delta` 并调整 `self.top = (start + top_delta).max(0)`，保证视口中的锚点内容不发生跳动。

每个可见行表示为 `TranscriptRow`，携带 `cell_id`、`line_index`、`document_row` 与 `finalized` 标志。cell 之间的空白分隔行只有在相邻两个 cell 都已定稿时才标记为 `finalized`，保证 Inline 模式可以安全地按保守前缀提交。

## 工具活动分组与单块披露

### ActivityGroup 聚合

`ToolRenderer::activity_group` 或声明式 `UiRenderDescriptor` 的 `group_key` / `group_label` 可返回 `ToolGroupHint`。相邻且 `hint.key` 相同的工具调用会合并为单个可折叠的 `CellKind::ActivityGroup`：

- 首个独立 `Tool` cell 会在原位置升级为 `ActivityGroup`，保留原有 `CellId` 与索引，不破坏已有的选区坐标。
- 若两个同组工具调用之间仅隔着一个已定稿、且只包含思考/空白内容的助手 cell，该思考文本会被吸收进活动组（`ActivityEntry::AbsorbedThinking`），展开活动组时可见。
- **Inline 提交边界保护**：`try_coalesce_tool` 会检查 `target_idx < transcript.committed_cell_count`（以及被吸收思考单元是否小于 `committed_cell_count`）；已提交到终端原生 scrollback 的历史单元绝不再参与聚合，防止历史与屏幕状态不一致。
- 折叠态最多直接展示最近 `MAX_COLLAPSED_GROUP_ITEMS = 3` 条工具摘要（存在运行中条目时优先保留运行中条目），并显示运行态 spinner、调用数与累计耗时；超出部分提示 `… +N more (click or Ctrl+O to expand)`。

### 单块披露（Per-block Disclosure）

工具调用、活动组、多行自定义条目、摘要块与思考块均支持独立展开/折叠覆盖（`expanded_overrides`）：

- 鼠标点击可折叠块的首行标题（思考块为 `▸ ` 开头的标题行）。
- 按 `Alt+E` 切换当前聚焦或最新的可折叠块。
- 按 `Ctrl+O` 全局切换工具输出展开/折叠，同时清除对应类型的单块覆盖以保持统一。
- 按 `Ctrl+T` 全局切换思考块显隐，同时清除思考块的单块覆盖。

## 行预截断与视觉行截断

工具输出中的无换行超长载荷（例如压缩后的 JSON、base64 块）会严重拖慢软换行布局。`tool.rs` 在换行前实施两级边界保护：

1. **单逻辑行预截断**：`pretruncate_line` 对超过 `MAX_TOOL_LINE_BYTES = 16 KiB` 的单行按 UTF-8 字符边界截取头尾，中间以 ` … ` 连接，再交给 `wrap_line` 处理。
2. **视觉行上限与计数上限**：
   - 折叠态默认保留 `GENERIC_COLLAPSED_LINES = 4` 条视觉行（`render_output_text` 从头部保留；`render_output_text_tail` 在非错误状态下从尾部保留，适合命令流式输出）。
   - 展开态上限为 `EXPANDED_LINE_CAP = 400` 条视觉行。
   - 计算剩余被隐藏行数时，最多对 `VISUAL_COUNT_LOGICAL_LIMIT = 2000` 条逻辑行执行完整换行测量，超出部分按逻辑行计数，避免超大输出卡顿。

## 增强 Diff 渲染器与无 chrome 选区复制

Diff 模块位于 `crates/loom-tui/src/diff/`，由 `unified.rs`、`split.rs`、`word.rs` 组成，最多渲染 `MAX_DIFF_LINES = 2000` 行。

### 布局切换阈值

| `DiffLayout` | 行为 |
|---|---|
| `Auto`（默认） | 宽度 `>= 120` 列（`SPLIT_AUTO_MIN_WIDTH`）时使用分栏，否则 unified |
| `Unified` | 始终使用单列 unified 视图 |
| `Split` | 宽度 `>= 80` 列（`SPLIT_FORCE_MIN_WIDTH`）时使用 50/50 分栏，否则回退 unified |

### 双状态 hunk 语法高亮与词级 diff

- **双状态 `syntect` 高亮**：每个 hunk 为旧版本（`old_hl`）与新版本（`new_hl`）维护独立的 `LineHighlighter` 多行解析状态。删除行只推进 `old_hl`，新增行只推进 `new_hl`，上下文行同步推进两者。这样删除行上未闭合的字符串或注释不会污染后续新增行的语法着色。
- **词级 diff**：对成对的 `-` / `+` 变更块进行行内 token 对比，仅对实际变更片段施加增强背景与加粗（在 `ColorDepth::None` 下退化为 `REVERSED` 修饰符）。
- **颜色深度自适应**：`TrueColor`/`Ansi256` 使用低饱和背景底色 + 高亮词级背景；`Ansi16` 使用前景色 + 反白强调；`None` 仅使用无色修饰符。

### 无 chrome 选区复制

`selection.rs` 的选区端点使用渲染坐标 `(cell_id, line_index, char_offset)`，跨重绘与滚动保持稳定。提取剪贴板文本时，会调用 `detect_diff_chrome` 识别并剔除装饰性字符（chrome）：

- **Unified**：跳过行号槽（如 `  12 │ `），仅复制内容列。
- **Split**：根据起点位于中线分隔符 ` │ ` 的左侧或右侧锁定目标列（`SplitSide::Left` 或 `SplitSide::Right`），跳过对侧内容、空占位行以及两侧行号槽和分隔符，并修剪左侧行尾填充空格。
- 提取结果经 `sanitize_text` 清洗并按 UTF-8 字符边界截断至 `MAX_CLIPBOARD_BYTES`（256 KiB）。

## Markdown 渲染与 Thinking Markdown

- **增量缓存**：`MarkdownCache` 对流式助手消息按块边界缓存已定稿段落，避免每次 delta 重解析整条消息。
- **窄屏表格转置**：当表格列数 `>= 2` 且可用宽度 `< cols * MIN_COLUMN_WIDTH`（`MIN_COLUMN_WIDTH = 8`）时，`markdown/blocks.rs` 不再将多列强行挤压为竖向单字，而是自动转置为以 `───` 分隔的 `Header: Value` 记录块。
- **Thinking Markdown**：当 `thinking_visible` 开启时，思考内容通过 `render_markdown` 渲染（保留标题、代码块、列表等排版），叠加 `theme.thinking` 样式并添加 `▸ ` / `  ` 前缀。折叠态仅展示单行摘要、字符数与 `Ctrl+T` 提示。
- **宿主转换管线**：`MarkdownTransformPipeline` 在布局前按注册顺序对助手文本与摘要正文应用只读展示转换，转换异常或超限时安全回退原文。

## 输入框上边框活动态与 4 级优先级 Footer

### 输入框上边框

`view/composer.rs` 将运行态活动状态直接融入输入框顶部边框，避免在常规视口下与 Footer 重复占用信息空间：

- 左侧标题显示 spinner + 活动标签（`Working` / `Compacting` / `Retrying`）+ 耗时 + 活跃后台任务/子代理数，空间不足时依次收起后台工作量与活动标签，只保留高优先级徽章。
- 输入匹配到宿主 `InputPrefixSpec` 时，边框与标签按 `spec.accent` 染色并显示前缀标签。
- 权限模式描述符声明 `PermissionModeRisk::High` 时边框染为 `theme.error` 并显示 `! <label> · high risk`；`Medium` 染为 `theme.warning`。
- 右侧标题在输入框内容超过可视高度（`MAX_COMPOSER_ROWS = 8`）时显示 `↑ N more`。

### Footer 4 级优先级降级

单行 Footer 由 `view/footer_priority.rs` 按 `Critical > High > Normal > Low` 四级顺序逐层舍弃低优先级整组，直到左右两端至少保留 1 列间隔；即使只剩 `Critical` 仍超宽时才退化为截断：

| 优先级 | 代表内容 |
|---|---|
| `Critical` (0) | 选区模式提示、`! N approvals`、断线重连/持续告警、`status_hint`、`waiting for input`、`↓ new output`、暂停/只读/可恢复标识；输入框折叠时承载活动 spinner |
| `High` (1) | `⚠ N` 诊断计数徽章、Vim 模式标签、宿主 Footer 描述符、上下文占用率 `ctx XX%`（`>=70%` 警告色，`>=90%` 错误色） |
| `Normal` (2) | 缓存命中率 `cache XX%`、输出速率 `XX tok/s`、空闲态后台任务/子代理数、`SessionInfo.metadata["footer"]`、扩展状态项、`PgUp: older history` |
| `Low` (3) | 欢迎页 `brand_label`、会话 ID/名称（可通过 `show_session_id` 关闭）、滚动百分比 `↑ XX%` |

注：美元成本（`$cost`）有意不在单行 Footer 中常驻展示，保留在服务端 `/cost` 或 `/status` 等命令中。
