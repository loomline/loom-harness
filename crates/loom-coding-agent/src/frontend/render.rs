use loom_core::{AgentEndReason, AgentEvent, ContentBlock, MessageDelta};

const MAX_TOOL_ARGS_CHARS: usize = 200;
const MAX_TOOL_OUTPUT_CHARS: usize = 2000;
const MAX_TOOL_OUTPUT_LINES: usize = 30;

/// Plain-text, line-based terminal renderer for [`AgentEvent`]s.
///
/// Writes streaming text/thinking deltas verbatim and summarises tool calls and
/// errors. Never panics on write errors; they are ignored.
pub struct Renderer<W: std::io::Write> {
    out: W,
    /// True when something has been written on the current line that does not
    /// yet end with a newline.
    mid_line: bool,
    /// True while inside a streamed thinking block.
    thinking_open: bool,
}

impl<W: std::io::Write> Renderer<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            mid_line: false,
            thinking_open: false,
        }
    }

    pub fn render(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageUpdate { delta } => match delta {
                MessageDelta::TextDelta { delta, .. } => self.render_text_delta(delta),
                MessageDelta::ThinkingDelta { delta, .. } => self.render_thinking_delta(delta),
                MessageDelta::BlockEnd { .. } => {
                    if self.thinking_open {
                        self.write_str("\n");
                        self.thinking_open = false;
                        self.mid_line = false;
                    }
                }
                MessageDelta::SignatureDelta { .. }
                | MessageDelta::ToolCallStart { .. }
                | MessageDelta::ToolCallArgsDelta { .. } => {}
            },
            AgentEvent::MessageEnd { .. } => {
                self.ensure_line_start();
            }
            AgentEvent::ToolExecutionStart {
                tool_name,
                arguments,
                ..
            } => {
                self.ensure_line_start();
                let args = truncate_chars(&compact_json(arguments), MAX_TOOL_ARGS_CHARS);
                self.write_str(&format!("● {tool_name} {args}\n"));
            }
            AgentEvent::ToolExecutionEnd {
                result, is_error, ..
            } => {
                self.ensure_line_start();
                let raw_text = tool_result_text(&result.content);
                let text = if raw_text.is_empty() {
                    "(no output)".to_string()
                } else {
                    truncate_tool_output(&raw_text)
                };
                let marker = if *is_error { "✗" } else { "✓" };
                self.write_str(&format!("  {marker} {text}\n"));
            }
            AgentEvent::Error { error } => {
                self.ensure_line_start();
                self.write_str(&format!("error: {error}\n"));
            }
            AgentEvent::AgentEnd { reason } => {
                self.ensure_line_start();
                match reason {
                    AgentEndReason::Completed | AgentEndReason::Error => {}
                    AgentEndReason::Cancelled => self.write_str("[cancelled]\n"),
                    AgentEndReason::MaxTurns => self.write_str("[stopped: max turns]\n"),
                    AgentEndReason::Suspended => self.write_str("[suspended]\n"),
                }
            }
            AgentEvent::AgentStart
            | AgentEvent::TurnStart { .. }
            | AgentEvent::MessageStart { .. }
            | AgentEvent::ToolExecutionUpdate { .. }
            | AgentEvent::RetryStart { .. }
            | AgentEvent::RetryEnd { .. }
            | AgentEvent::CompactionStart { .. }
            | AgentEvent::CompactionEnd { .. }
            | AgentEvent::TurnEnd { .. }
            | AgentEvent::BoundaryEntries { .. }
            | AgentEvent::Custom(_) => {}
        }
        let _ = self.out.flush();
    }

    pub fn flush(&mut self) {
        let _ = self.out.flush();
    }

    pub fn into_inner(self) -> W {
        self.out
    }

    fn render_text_delta(&mut self, delta: &str) {
        if self.thinking_open {
            if self.mid_line {
                self.write_str("\n");
            }
            self.thinking_open = false;
            self.mid_line = false;
        }
        if delta.is_empty() {
            return;
        }
        self.write_str(delta);
        self.mid_line = !delta.ends_with('\n');
    }

    fn render_thinking_delta(&mut self, delta: &str) {
        if !self.thinking_open {
            self.write_str("\n[thinking] ");
            self.thinking_open = true;
            self.mid_line = true;
        }
        if delta.is_empty() {
            return;
        }
        self.write_str(delta);
        self.mid_line = !delta.ends_with('\n');
    }

    /// Close any in-progress thinking block or mid-line content so the next
    /// event starts on a fresh line.
    fn ensure_line_start(&mut self) {
        if self.mid_line {
            self.write_str("\n");
        }
        self.mid_line = false;
        self.thinking_open = false;
    }

    fn write_str(&mut self, text: &str) {
        let _ = self.out.write_all(text.as_bytes());
    }
}

fn compact_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// Plain-text projection of tool result content for terminal output: text
/// blocks verbatim, media blocks as `[image]` placeholders, nested tool
/// results flattened.
fn tool_result_text(blocks: &[ContentBlock]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => parts.push(text.clone()),
            ContentBlock::Media { .. } => parts.push("[image]".to_string()),
            ContentBlock::ToolResult { content, .. } => parts.push(tool_result_text(content)),
            _ => {}
        }
    }
    parts.join("\n")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn truncate_tool_output(text: &str) -> String {
    let line_count = text.lines().count();
    let (mut out, mut truncated) = if line_count > MAX_TOOL_OUTPUT_LINES {
        let joined = text
            .lines()
            .take(MAX_TOOL_OUTPUT_LINES)
            .collect::<Vec<_>>()
            .join("\n");
        (joined, true)
    } else {
        (text.to_string(), false)
    };
    if out.chars().count() > MAX_TOOL_OUTPUT_CHARS {
        out = out.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
        truncated = true;
    }
    if truncated {
        out.push_str("\n… (truncated)");
    }
    out
}
