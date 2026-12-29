# 扩展与宿主集成

[English](./../en/extending.md) · [返回 README](../../README.zh-CN.md)

`loom-tui` 遵循微内核与插件化原则：任何应用特有的工具视图、消息分类、前缀路由、偏好存储或品牌信息都通过公共 trait、注册表与声明式契约由宿主注入，不进入前端 crate 源码。

## Secondary Host 设计原则

- **零领域硬编码**：`loom-tui` 不识别具体工具名、具体斜杠业务命令或具体文件布局。
- **全部可禁用、可替换**：每项能力（剪贴板图片、历史持久化、偏好持久化、欢迎页、会话 ID 前缀、鼠标捕获）都支持显式关闭或替换为自定义实现。
- **协议驱动**：扩展命令、权限模式、主题调色板、UI 描述符与结构化渲染槽位均由 `app-server` 通过协议下发，外部宿主无需 fork `loom-tui` 即可完成定制。

## RunOptions 构建器参考

通过 `RunOptions::new(start: SessionTarget)` 创建配置并链式调用以下构建方法。`SessionTarget` 支持 `New { model }`、`NewWithProfile { model, profile }`、`Resume(id)` 与 `ReadOnly(id)`。

| 构建方法 | 作用与默认值 |
|---|---|
| `with_workspace(workspace)` | 设置初始连接展示的工作区标签（默认 `None`） |
| `with_theme_mode(ThemeMode)` | 主题模式：`Auto`（默认）、`Dark`、`Light` |
| `with_theme_name(name)` | 按名称匹配服务端下发的 `ThemeDescriptor` |
| `with_model_override(model)` | 初始会话模型与该值不同时，首帧前发送 `session/set_model` |
| `with_terminal_mode(TerminalMode)` | 强制指定 `Fullscreen` 或 `Inline`，覆盖能力自动探测与保存偏好 |
| `with_notifications(NotificationSettings)` | 配置终端桌面通知策略 |
| `with_keymap(KeyMap)` | 设置解析后的上下文键位映射（默认 `default_keymap()`） |
| `with_vim(VimSettings)` | 配置输入框 Vim 模式与退出序列 |
| `with_mouse(MouseSettings)` | 配置鼠标捕获与划选即复制（copy-on-select） |
| `with_show_session_id(bool)` | 控制 Footer 是否渲染默认会话 ID/名称（默认 `true`） |
| `with_tool_renderers(ToolRendererRegistry)` | 注册自定义工具渲染器 |
| `with_item_renderers(TranscriptItemRendererRegistry)` | 注册自定义转录条目分类器 |
| `with_markdown_transform(Arc<dyn MarkdownTransform>)` | 追加仅用于展示的 Markdown 转换器（按注册顺序执行） |
| `with_welcome(WelcomeSpec)` | 注入空状态欢迎页与 Footer 品牌标签 |
| `with_welcome_builder(WelcomeBuilder)` | 每次 `SessionInfo` 更新时动态重建 `WelcomeSpec` |
| `with_initial_commands(commands)` | 初始会话打开后按顺序执行的一次性 `/` 命令列表 |
| `with_history_store(store)` / `without_history_store()` | 注入或禁用持久化输入历史存储（默认禁用） |
| `with_preferences_store(store)` / `without_preferences_store()` | 注入或禁用持久化 UI 偏好存储（默认禁用） |
| `with_resume_hint_template(template)` | 退出 Fullscreen 后向 stdout 打印的恢复提示模板（`{id}` 替换为会话 ID） |
| `with_clipboard_provider(Option<Arc<dyn ClipboardProvider>>)` | 替换或禁用（`None`）`Ctrl+V` 图片剪贴板提供者（默认 `SystemClipboardProvider`） |
| `with_input_prefix(spec)` / `with_input_prefixes(specs)` | 注册一个或替换全部通用输入前缀路由 |

## 工具渲染：ToolRenderer 与 ToolRendererRegistry

`ToolRendererRegistry` 支持精确工具名与命名空间前缀（`<namespace>:<tool>` 或 `<namespace>/<tool>`）匹配。优先级为：**精确名 > 最长匹配命名空间 > fallback（默认 `GenericToolRenderer`）**。可通过 `set_generic` 替换默认 fallback。

### trait 方法一览

| 方法 | 是否必需 | 说明 |
|---|---|---|
| `render_header(name, arguments, theme, width)` | 是 | 渲染工具调用标题行与参数摘要，换行至 `width` |
| `render_output(view, expanded, theme, width)` | 是 | 渲染工具输出，可借助 `render_output_text` / `render_output_text_tail` |
| `collapsed_lines(name)` | 否 | 折叠态显示行数，默认 `GENERIC_COLLAPSED_LINES`（4） |
| `child_session_id(tool_name, output)` | 否 | 从已完成工具输出中提取关联子会话 ID，用于侧边面板联动 |
| `format_progress(tool_name, progress)` | 否 | 返回 `Some(text)` 覆盖运行中默认的 `progress: <raw>` 行 |
| `activity_group(name, arguments)` | 否 | 返回 `Some(ToolGroupHint)`，使相邻同 `key` 调用折叠为 `ActivityGroup` |
| `render_approval_args(name, arguments, theme, width)` | 否 | 返回 `Some(lines)` 覆盖审批模态框中默认的格式化 JSON 参数预览 |

### 完整示例

```rust
use std::borrow::Cow;
use std::sync::Arc;

use loom_tui::tool::{
    GENERIC_COLLAPSED_LINES, Line, Span, ToolGroupHint, ToolRenderer, ToolRendererRegistry,
    ToolView, dim_span, render_output_text_tail, single_line, string_arg, tool_span,
};
use loom_tui::theme::Theme;
use loom_tui::width::wrap_line;
use serde_json::Value;

struct ShellToolRenderer;

impl ToolRenderer for ShellToolRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let cmd = string_arg(arguments, &["command", "cmd"]).unwrap_or("");
        let mut spans = vec![tool_span(single_line(name), theme)];
        if !cmd.is_empty() {
            spans.push(Span::raw(" "));
            spans.push(dim_span(single_line(cmd), theme));
        }
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_output_text_tail(view, expanded, self.collapsed_lines(view.name), theme, width)
    }

    fn collapsed_lines(&self, _name: &str) -> usize {
        GENERIC_COLLAPSED_LINES
    }

    fn activity_group(&self, _name: &str, arguments: &Value) -> Option<ToolGroupHint> {
        let cmd = string_arg(arguments, &["command", "cmd"])?;
        Some(ToolGroupHint {
            key: Cow::Borrowed("shell-exec"),
            active_label: Cow::Borrowed("Running commands"),
            done_label: Cow::Borrowed("Ran commands"),
            item_summary: single_line(cmd),
        })
    }

    fn format_progress(&self, _tool_name: &str, progress: &str) -> Option<String> {
        let trimmed = progress.trim();
        (!trimmed.is_empty()).then(|| format!("live: {trimmed}"))
    }

    fn render_approval_args(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let cmd = string_arg(arguments, &["command", "cmd"])?;
        Some(wrap_line(Line::from(dim_span(cmd, theme)), width))
    }

    fn child_session_id(&self, _tool_name: &str, output: &str) -> Option<String> {
        output
            .strip_prefix("child_session:")
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    }
}

fn build_registry() -> ToolRendererRegistry {
    ToolRendererRegistry::new()
        .with_renderer("run_shell", Arc::new(ShellToolRenderer))
        .with_namespace("mcp", Arc::new(ShellToolRenderer))
}
```

## 自定义转录条目：TranscriptItemRenderer

默认情况下，所有 user 角色消息都渲染为普通对话。宿主可实现 `TranscriptItemRenderer` 并注册到 `TranscriptItemRendererRegistry`，将特定协议消息识别为通用 `TranscriptItem`（例如扩展通知或子代理完成报告）：

```rust
use loom_app_client::Message;
use loom_tui::{TranscriptItem, TranscriptItemRenderer};

struct NoticeItemRenderer;

impl TranscriptItemRenderer for NoticeItemRenderer {
    fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        let text = message.text_content();
        let body = text.strip_prefix("[notice] ")?;
        Some(TranscriptItem {
            custom_type: "host_notice".to_string(),
            header: "Host Notice".to_string(),
            meta: vec!["system".to_string()],
            text: body.to_string(),
            child_session_id: None,
        })
    }
}
```

- 按注册顺序咨询，首个返回 `Some(TranscriptItem)` 的分类器生效。
- 若设置了 `child_session_id`，`Transcript::latest_child_session_id()` 会将其纳入侧边面板联动目标。
- 多行 `TranscriptItem` 默认折叠为首行预览，点击或按 `Ctrl+O` / `Alt+E` 可展开。

## 声明式扩展 UI

服务端扩展可通过 `loom-ui-contract` 描述符下发无代码 UI，前端完全基于契约渲染：

- **呈现插槽 `UiSlot`**：共 7 个插槽：`Status`、`Widget`、`Header`、`Footer`、`Toast`、`AboveEditor`、`BelowEditor`。
  - `AboveEditor` 与 `BelowEditor` 支持多行显示（每槽最多 `MAX_WIDGET_SLOT_LINES = 6` 行），当 `descriptor.lines` 非空时优先渲染多行数组，否则回退到 `descriptor_label`。
  - `Toast` 插槽支持 `ttl_ms` 自动过期，未指定时默认 `DEFAULT_TOAST_TTL_MS = 5000`（5 秒）。内容相同的 toast 保留原始计时器，内容变更则重置倒计时。
- **结构化渲染描述符 `UiRenderDescriptor`**：按 `(extension, kind, custom_type)` 键索引，提供 `fallback_text`、`title`、`label`、`accent`、`structured_content`、`slots`（`UiRenderSlots`：`header`/`summary`/`body`/`detail`）以及可选 `group_key` / `group_label`（与工具活动分组联动）。
- **自定义文档 `UiDocument`**：在模态框内渲染，支持 `UiNode::Text`、`UiNode::Markdown`、`UiNode::List`、`UiNode::Progress` 与交互控件（选择、输入、密文输入等）。模态框上限为 `MAX_EXTENSION_UI_LINES = 512` 行，支持 `Tab` / `Shift+Tab` 切换焦点、`Alt+R` 显示/隐藏密文、`Enter` 下一步或提交、`Ctrl+S` 直接提交、`Esc` 取消。

## 通用输入前缀路由：InputPrefixSpec

宿主可在不修改前端词法逻辑的前提下，将输入框前缀路由到服务端命令：

```rust
use loom_tui::InputPrefixSpec;

let prefix = InputPrefixSpec::new("!", "shell", "shell").with_accent(true);
```

- `match_input_prefix` 始终采用**最长前缀匹配**，忽略空前缀，与注册顺序无关。
- 前缀激活且后缀非空时，输入框顶部边框显示 `spec.label`（`accent: true` 时使用 `theme.accent` 着色）。
- 提交后调用目标服务端 `command`，并将去除首尾空白的后缀作为参数传递。

## 可注入宿主服务接口

### ClipboardProvider

控制 `Ctrl+V` 剪贴板图片粘贴。默认为 `SystemClipboardProvider`（macOS 使用 `pngpaste` / `osascript`、Linux 使用 `wl-paste` / `xclip`、Windows 使用 PowerShell），输出严格限长至 `MAX_ATTACHMENT_BYTES`，临时文件采用 `0o700` 目录 / `0o600` 文件权限并在 Drop 时清理。

```rust
pub trait ClipboardProvider: Send + Sync {
    fn read_image(&self) -> Result<Option<ClipboardImage>, String>;
}
```

传入 `RunOptions::with_clipboard_provider(None)` 可完全禁用 `Ctrl+V` 图片粘贴。

### PromptHistoryStore

持久化输入框历史记录，默认 `None`（仅内存）：

```rust
pub trait PromptHistoryStore: Send + Sync {
    fn load(&self) -> Vec<String>;   // 按从旧到新顺序返回
    fn append(&self, entry: &str);   // 持久化单条已提交提示
}
```

### UiPreferencesStore

持久化用户切换的本地显示偏好（`/vim`、`/theme`、`/diff`、`/display`、`/display reflow`、`/verbose`、`/reveal`），默认 `None`。未知枚举字符串会被安全忽略。

```rust
pub trait UiPreferencesStore: Send + Sync {
    fn load(&self) -> UiPreferences;
    fn save(&self, prefs: &UiPreferences);
}
```

## 欢迎页与退出恢复提示

### WelcomeSpec 与 WelcomeBuilder

当会话尚无转录行时在视口内渲染，收到输出后自动消失；若设置了 `brand_label`，该标记会以 `Low` 优先级保留在 Footer 左侧。

- `logo_image: Option<WelcomeImage>`：PNG 字节与目标单元格尺寸 `cols × rows`，支持 Kitty/iTerm2 协议时直接绘制，否则回退为半块字符或纯文本。
- `logo_color: Vec<Vec<WelcomeLogoSpan>>` / `logo_plain: Vec<String>`：彩色与 `NO_COLOR` 纯文本回退 Logo。
- `title`、`tagline`、`card_title`、`card_lines: Vec<WelcomeCardLine>`、`shortcuts_title`、`examples`、`shortcuts: Vec<WelcomeShortcut>`、`compact_hint`：完整描述标题、状态卡片（带 `WelcomeTone` 语义色）、示例与快捷键提示。
- `WelcomeBuilder`：包装 `Fn(&SessionInfo) -> WelcomeSpec + Send + Sync`，每当会话元数据变更时动态刷新欢迎页。

### resume_hint_template

通过 `RunOptions::with_resume_hint_template("Resume: my-app --resume {id}")` 指定模板。退出 Fullscreen 模式且存在活跃会话 ID 时，前端在终端恢复后向 stdout 输出替换 `{id}` 后的单行摘要；未设置时默认输出 `Session: <id>`。
