# loom-tui

[English](./README.md)

面向 Loom `app-server` 客户端的通用终端前端引擎。基于 `ratatui`、`crossterm` 与 Tokio 构建，提供双模式渲染、差异化帧输出、同步更新、上下文敏感快捷键、声明式扩展 UI 与可插拔工具渲染能力。

## 概述与架构边界

`loom-tui` 是严格领域无关（domain-agnostic）的终端引擎，不内置任何具体工具名、编码工作流或单一应用假设。它仅通过 `loom-app-client` 与服务端通信，渲染服务端下发的描述符与命令：

- 直接依赖：`loom-protocol`、`loom-app-client`（`loom-ui-contract` 中的 UI 描述符、文档与插槽契约通过 `loom-protocol` / `loom-app-client` 传递与复用）。
- 严格禁止依赖：`loom-core`、`loom-coding-agent` 或任何应用层 crate。
- 面向 Secondary Host：任意外部宿主应用都可以通过 `RunOptions` 注册自定义工具渲染器、转录条目分类器、Markdown 转换器、输入前缀、剪贴板提供者、历史/偏好存储以及欢迎页，无需修改 `loom-tui` 源码。

## 核心特性

- **双渲染模式**：支持 `Fullscreen`（备用屏幕 + `ratatui` 差异化绘制 + 鼠标捕获 + 应用托管滚动）与 `Inline`（保留终端原生 scrollback + 底部 live 区域 + `Alt+T` 临时全屏转录查看器 + 可选 `InlineReflowMode`）。
- **无闪烁同步输出**：帧写入统一经过 `TerminalOutput` 串行仲裁器，支持 DEC mode 2026（`CSI ? 2026 h` / `l`），确保控制序列不会插入帧绘制内部。
- **转录 Cell 模型与视口懒渲染**：超过 64 个 cell 自动启用视口懒渲染，超过 128 个缓存 cell 自动回收离屏缓存，并在流式重排时通过 `top_delta` 保持视口锚点稳定。
- **工具活动分组与按块披露**：连续且共享 `ToolGroupHint::key` 的工具调用自动折叠为 `ActivityGroup`（可吸收夹在中间的纯思考单元），支持点击、`Alt+E` 单块展开与 `Ctrl+O` 全局切换。
- **增强 Diff 与无 chrome 选区复制**：支持 unified/split（`Auto` 在 `>=120` 列自动分栏，`Split` 在 `>=80` 列分栏）、双状态 `syntect` hunk 语法高亮与词级 diff；复制选区时自动剥离行号槽与分栏分隔线。
- **Markdown 与窄屏自适应**：增量流式 `MarkdownCache`，窄屏表格自动转置为 `Header: Value` 记录块，Thinking 内容支持 Markdown 渲染，单行超长工具输出在换行前按 16 KiB 边界预截断。
- **完整输入工效与交互**：`Ctrl+C` 四级阶梯、`Ctrl+R` 历史反搜、`PasteBurst` 防误提交、拖放文件自动附加、`Ctrl+V` 剪贴板图片粘贴、Vim 模式、外部 `$EDITOR`、排队/Steer 输入预览以及完整的居中只读检视模态框。
- **保守终端能力探测**：基于 `CapabilityProfile` 按环境探测 `ColorDepth`（遵守 `NO_COLOR`）、OSC 11 + DA1 主题背景探测、Kitty 键盘增强协议、OSC 52、OSC 133、OSC 8、OSC 7501 与 Kitty/iTerm2 内联图片。

## 布局示意

### Fullscreen 模式

备用屏幕完全由 `loom-tui` 托管，支持多标签栏、侧边面板（`Alt+O`）、居中模态框以及基于 cell 坐标的选区与滚动。

```text
┌─ [1] main  [2] worker · ! 1 approval ────────────────────────────────┐
│ 你: 检查 crates/loom-tui 的 diff 渲染实现                              │
│                                                                      │
│ ▸ 思考中 (342 chars) · Ctrl+T                                        │
│ ✓ 读取 3 个文件 (3 calls · 0.4s)                                      │
│   └ crates/loom-tui/src/diff/mod.rs                                  │
│   └ crates/loom-tui/src/diff/unified.rs                              │
│   └ crates/loom-tui/src/diff/split.rs                                │
│                                                                      │
│ 已完成分析，建议在宽屏下使用分栏布局。                                 │
├─ Queued (1) · Alt+Up / /dequeue to edit last ────────────────────────┤
│ ↳ [follow-up] 补一份回归测试                                          │
├─ ⠋ Working · 2.4s · 1 agent ─────────────────────────────────────────┤
│ >                                                                    │
└──────────────────────────────────────────────────────────────────────┘
◆ app · session-1 · model-x · ctx 42% · cache 78% · 48 tok/s
```

### Inline 模式

已定稿（finalized）的转录行直接提交到终端原生 scrollback，仅底部 live 区域（活跃输出、排队输入、输入框与 footer）重绘，保持终端原生文本选择可用。

```text
你: 总结本次改动
✓ 搜索代码 (2 calls · 0.2s)
已更新 2 个文件。
                      ← 以上已提交至终端原生 scrollback（可原生选中/复制）
────────────────────────────────────────────────────────────────────────
▸ 正在生成总结…       ← live 区：随输出刷新，定稿后按前缀顺序提交
┌──────────────────────────────────────────────────────────────────────┐
│ >                                                                    │
└──────────────────────────────────────────────────────────────────────┘
PgUp: older history · session-1 · ctx 35% · cache 80%
```

## Quick Start

最小接入示例：通过 `loom-app-client` 连接任意兼容的 `app-server`，使用 `RunOptions` 配置选项并调用 `run_tui`。

```rust
use std::sync::Arc;

use loom_app_client::{AppClient, EventStream};
use loom_tui::{
    InputPrefixSpec, RunOptions, SessionTarget, TerminalMode, ThemeMode, ToolRendererRegistry,
    WelcomeSpec, run_tui,
};

async fn start(client: AppClient, events: EventStream) -> Result<(), loom_tui::TuiError> {
    let options = RunOptions::new(SessionTarget::New { model: None })
        .with_workspace("/path/to/workspace")
        .with_theme_mode(ThemeMode::Auto)
        .with_terminal_mode(TerminalMode::Fullscreen)
        .with_tool_renderers(ToolRendererRegistry::new())
        .with_welcome(WelcomeSpec::new("my-app").with_brand_label("◆ my-app"))
        .with_input_prefix(InputPrefixSpec::new("!", "shell", "shell"))
        .with_resume_hint_template("Resume with: my-app --resume {id}")
        .with_clipboard_provider(Some(Arc::new(loom_tui::SystemClipboardProvider)));

    run_tui(client, events, options).await
}
```

多连接、多工作区宿主可直接调用 `run_tui_shell(connections, options)`：每个 `Connection` 代表一个工作区边界（拥有独立的 `AppClient`、`EventStream` 与可选 `Reconnector`），每个标签页归属于唯一连接。

## 专题文档

- [架构与渲染管线](./docs/zh/architecture.md)：数据流、双渲染模式、转录 Cell 与懒渲染、活动分组、Enhanced Diff、Markdown 与 Footer 降级策略。
- [扩展与宿主集成](./docs/zh/extending.md)：Secondary Host 设计原则、`RunOptions` 构建器参考、`ToolRenderer`、`TranscriptItemRenderer`、声明式 UI、输入前缀及可注入存储/剪贴板接口。
- [交互、模态框与快捷键](./docs/zh/interactions.md)：输入工效、排队/Steer 输入、阻塞交互（审批与提问）、居中只读浮层、多标签与导航、默认快捷键与本地 `/` 命令。
- [终端协议与兼容性](./docs/zh/terminal-protocols.md)：`CapabilityProfile`、`ColorDepth`、OSC 11 + DA1 探测、Kitty 键盘增强、DEC 2026、信号恢复、OSC 52/133/8/7501、内联图片与兼容性矩阵。

## 开发与测试

```sh
# 运行 loom-tui 全部单元与集成测试（含 insta 快照测试）
cargo test -p loom-tui

# 运行 clippy 与格式检查
cargo fmt --all -- --check
cargo clippy -p loom-tui --all-targets -- -D warnings

# 仓库级边界与文件行数门禁
python tools/check_file_size.py
python tools/check_boundaries.py

# 可选：tmux 复用器下的 inline 模式冒烟测试（未安装 tmux 时自动跳过）
python tools/tui_mux_smoke.py
```

快照测试文件位于 `crates/loom-tui/tests/snapshots/`，覆盖 Markdown 渲染、Footer 指标、活动状态、审批/提问模态框、选择器与 Vim 状态栏等核心视图。
