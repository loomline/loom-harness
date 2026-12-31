# 终端协议与兼容性

[English](./../en/terminal-protocols.md) · [返回 README](../../README.zh-CN.md)

`loom-tui` 采用保守的能力探测策略：只有当终端身份明确、处于本地 TTY、非 SSH 且不处于未确认透传的复用器内时，才会启用高级转义协议。所有输出都通过 `TerminalOutput` 串行化，避免帧数据与控制序列交错。

## CapabilityProfile 与模式自动选择

`CapabilityProfile::detect_from` 纯函数读取环境变量查找回调与 `is_tty`，不直接访问全局环境，便于确定性测试。以下任一条件满足时，不会声明高级终端能力：

- `is_tty == false`（输出被重定向或管道）。
- `TERM` 为空或为 `dumb`。
- 检测到 SSH（`SSH_CONNECTION`、`SSH_CLIENT` 或 `SSH_TTY` 非空）。
- 检测到复用器（`TMUX`、`ZELLIJ`/`ZELLIJ_SESSION_NAME`、`STY`，或 `TERM` 以 `tmux`/`screen` 开头）。注：当前保守实现不会仅凭外层 `TERM_PROGRAM` 假定复用器已启用透传。

默认模式选择规则（`preferred_mode`）：

1. 若调用方或持久化偏好显式指定 `TerminalMode`，优先遵守。
2. 否则仅在 `is_known_good_local()` 为真（本地 TTY、无 SSH、无复用器、同时支持 `synchronized_output` 与 `alternate_screen`）时选择 `Fullscreen`。
3. 其余场景（SSH、复用器、未知终端、老旧终端）默认选择 `Inline`，以最大限度保留原生 scrollback 与选择兼容性。

## ColorDepth 与 NO_COLOR

`ColorDepth::detect_from_env` 按以下严格优先级探测色深：

1. 非空 `NO_COLOR` → `ColorDepth::None`（遵循 no-color.org 规范：空值不禁用颜色）。即使在 SSH、复用器或非 TTY 下也生效。
2. `COLORTERM` 为 `truecolor` 或 `24bit`（大小写不敏感）→ `ColorDepth::TrueColor`。
3. `TERM` 包含 `256color` → `ColorDepth::Ansi256`。
4. 其余情况 → `ColorDepth::Ansi16`。

`Theme::adapt_for_color_depth` 会将所有语义样式（含 Diff 底色、语法高亮与服务器下发主题）降级至目标色深。在 `ColorDepth::None` 下移除全部前景色、背景色与下划线色，保留粗体、斜体等修饰符，并为 `selection` 添加 `REVERSED` 以保证选中态清晰可辨。

## 主题解析与 OSC 11 + DA1 哨兵探测

在 `ThemeMode::Auto` 下，若无法从环境变量（例如 `COLORFGBG`）判断背景明暗且 stdin 为 TTY，`theme.rs` 会发送组合探测序列 `\x1b]11;?\x07\x1b[c`（OSC 11 背景色查询 + DA1 主设备属性哨兵），超时上限为 `OSC11_PROBE_TIMEOUT = 100ms`：

- 若终端返回 OSC 11 颜色（支持 2 位或 4 位十六进制 RGB），按亮度公式 `0.299*R + 0.587*G + 0.114*B >= 0.5` 判为 `Background::Light`，否则 `Background::Dark`。
- 若终端不支持 OSC 11，随后的 DA1 响应（如 `\x1b[?62;1;2;6c`）被 `contains_da1_response` 捕获，探测立即结束返回 `Osc11ProbeOutcome::Done`，避免白白等待满 100ms 超时。
- Unix 上临时关闭 `ICANON` 与 `ECHO` 后立即恢复 `termios`，确保不会影响终端状态。

## 键盘增强协议（Kitty CSI u）

当 `is_tty && !ssh && multiplexer.is_none() && kitty_keyboard` 成立时，`TerminalSession` 会下发 `PushKeyboardEnhancementFlags(DISAMBIGUATE_ESCAPE_CODES)`，使 `Shift+Enter`、`Ctrl+/`、`Alt+Enter` 等组合键能够被无歧义区分。退出、挂起或 panic 恢复时严格配对发送 `PopKeyboardEnhancementFlags`。

## 同步输出（DEC 2026）与信号恢复

- **DEC mode 2026**：支持 `synchronized_output` 的终端在每帧前后包裹 `SYNC_BEGIN`（`\x1b[?2026h`）与 `SYNC_END`（`\x1b[?2026l`）。`FrameGuard` 在 `Drop` 中无条件补发 `SYNC_END`，即使渲染回调返回错误或发生 panic，也不会把终端锁死在同步更新模式。
- **信号与 panic 恢复**：
  - `run_shell_loop` 监听 `SIGTERM` 与 `SIGHUP` 实现干净退出。
  - `Ctrl+Z` 在 Unix 上先调用 `restore()` 恢复终端模式再发送 `SIGTSTP`，恢复运行后调用 `reenter()` 重建屏幕与输入模式。
  - 全局仅注册一次链式 panic hook：发生 panic 时根据原子状态 `TERMINAL_ACTIVE` 执行 `restore_terminal_io`，依次弹出 Kitty 键盘增强、关闭焦点/鼠标上报、关闭 bracketed paste、按需退出备用屏幕、关闭 raw mode、重置颜色并恢复光标显示。

## OSC 协议支持

| 协议 | 序列格式 | 用途与安全/门禁规则 |
|---|---|---|
| **OSC 52** | `\x1b]52;c;<base64>\x07` | 只写剪贴板（不读回），上限 `MAX_CLIPBOARD_BYTES = 256 KiB`；未确认透传的 tmux 下仍尝试直接发送标准 OSC 52 以便 `set-clipboard` 转发 |
| **OSC 133** | `\x1b]133;A\x07` / `B` / `C` | Inline 模式语义提示区标记（`PromptStart` / `CommandStart` / `CommandExec`），受 `osc133_prompt_zones` 门禁（启用 OSC 7501 时自动抑制以免终止程序状态） |
| **OSC 8** | `\x1b]8;;<url>\x07<label>\x1b]8;;\x07` | 终端超链接，受 `osc8_hyperlinks` 门禁；`url` 经 `sanitize_hyperlink_url` 校验（仅允许 `http://`、`https://` 与本地 `file://`，拒绝控制符、双向控制符、空白、ASCII 引号及超长 URL），并剔除 `label` 中的控制字符；校验失败则返回纯文本 `label`。系统打开链接 `open_external_url` 仅允许 `http://` 与 `https://`（拒绝全部 `file://`） |
| **OSC 7501** | `\x1b]7501;state=<state>\x1b\\` / `state=clear` | 上报语义程序状态（`working` / `blocked` / `done` / `error` / `clear`），受 `osc7501_status` 门禁，仅在状态变化时发送，并在退出/挂起时发送 `state=clear`；宿主可通过 `TerminalSession::set_program_app_id` / `encode_osc7501_with_app` 可选附加 `:app=<id>`（剔除 `:`、`;`、空白与控制符） |
| **桌面通知** | OSC 777 > OSC 9 > BEL | 按优先级选择；标题/正文清洗控制字符与 bidi 控制符，分别截断至 128 与 1024 字符 |

## 内联图片（Kitty 与 iTerm2）

`term/image.rs` 在 Fullscreen 模式下支持渲染欢迎页的 PNG Logo（`WelcomeImage`），受 `CapabilityProfile::inline_images` 门禁：

- **Kitty 图形协议**（Kitty、Ghostty、WezTerm）：按 `KITTY_CHUNK_LEN = 4096` 字节分片编码，首片为 `\x1b_Ga=T,f=100,i=1,c=<cols>,r=<rows>,q=2,m=<more>;<chunk>\x1b\\`，后续分片为 `\x1b_Gm=<more>;<chunk>\x1b\\`；退出或位置变更时通过 `\x1b_Ga=d,d=I,i=1,q=2\x1b\\` 删除旧图。
- **iTerm2 OSC 1337**（iTerm2）：发送 `\x1b]1337;File=inline=1;preserveAspectRatio=1;width=<cols>;height=<rows>:<base64>\x07`。由于该协议不支持按 placement 删除，不支持删除序列。
- 位置包裹：通过 `ESC 7` / `ESC [ row;col H` / `ESC 8` 保存并恢复光标。SSH、复用器与不支持终端返回 `None`，自动回退至半块字符或纯文本 Logo。

## 复用器、SSH 与 Windows 兼容性矩阵

基于 `term/capability.rs` 的精确能力表（仅本地 TTY、非 SSH、无复用器时启用终端家族能力）：

| 环境 / 终端 | 默认模式 | DEC 2026 | Kitty 键盘 | OSC 52 | 通知 | OSC 133 | OSC 8 | OSC 7501 | 内联图片 |
|---|---|---|---|---|---|---|---|---|---|
| iTerm2 | Fullscreen | 是 | 是 | 是 | OSC 777 / 9 / BEL | 是 | 是 | 是 | iTerm2 |
| Ghostty | Fullscreen | 是 | 是 | 是 | OSC 777 / 9 / BEL | 是 | 是 | 是 | Kitty |
| Kitty | Fullscreen | 是 | 是 | 是 | BEL | 是 | 是 | 是 | Kitty |
| WezTerm | Fullscreen | 是 | 是 | 是 | OSC 777 / BEL | 是 | 是 | 是 | Kitty |
| Foot | Fullscreen | 是 | 是 | 是 | BEL | 是 | 是 | 是 | 无 |
| Windows Terminal (`WT_SESSION`) | Fullscreen | 是 | 否 | 是 | OSC 9 / BEL | 否 | 是 | 否 | 无 |
| Alacritty | Inline | 否 | 是 | 否 | BEL | 否 | 是 | 否 | 无 |
| VSCode 终端 | Inline | 否 | 否 | 否 | BEL | 否 | 是 | 否 | 无 |
| xterm | Inline | 否 | 否 | 是 | BEL | 否 | 否 | 否 | 无 |
| Apple Terminal | Inline | 否 | 否 | 否 | BEL | 否 | 否 | 否 | 无 |
| tmux | Inline | 否 | 否 | 直接尝试发送 | 需透传确认 | 否 | 否 | 否 | 无 |
| GNU screen / Zellij | Inline | 否 | 否 | 否（Zellij 不支持透传） | 需透传确认 | 否 | 否 | 否 | 无 |
| SSH / `TERM=dumb` / 非 TTY | Inline | 否 | 否 | 否 | 否 | 否 | 否 | 否 | 无 |

提示：

- Alacritty、VSCode、xterm 与 Apple Terminal 因未声明 `synchronized_output`，自动选择 `Inline` 模式；用户仍可通过 `/display fullscreen` 或 `RunOptions::with_terminal_mode(TerminalMode::Fullscreen)` 手动启用。
- tmux 中若需启用 `OSC 52` 复制，请在 `.tmux.conf` 中配置 `set -g set-clipboard on`；如需验证复用器下的 Inline 行为，可运行 `python tools/tui_mux_smoke.py`。
- Windows 下 `crossterm` 通过 WinAPI 控制台模式处理鼠标捕获（不产生转义字节），`suspend()` 在非 Unix 平台为空操作。
