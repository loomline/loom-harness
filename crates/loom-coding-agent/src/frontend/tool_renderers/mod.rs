//! Coding-agent tool renderers registered with `loom-tui` at launch.
//!
//! The terminal frontend is tool-agnostic; each built-in tool has its own
//! [`ToolRenderer`] strategy so downstream hosts can override a single tool
//! renderer without replacing the rest of the coding-agent registry.

mod bash;
mod file_ops;
mod helpers;
mod notifications;
mod search;
mod subagent;

use std::sync::Arc;

use loom_tui::TranscriptItemRendererRegistry;
use loom_tui::tool::{ToolRenderer, ToolRendererRegistry};

pub use self::bash::{BASH_COLLAPSED_LINES, BashToolRenderer};
pub use self::file_ops::{EditToolRenderer, ReadToolRenderer, WriteToolRenderer};
pub use self::notifications::{SubagentNotificationRenderer, TaskNotificationRenderer};
pub use self::search::{GlobToolRenderer, GrepToolRenderer, LsToolRenderer};
pub use self::subagent::SubagentToolRenderer;

/// Build the registry of coding-agent transcript item renderers for TUI launch.
pub fn coding_transcript_item_renderers() -> TranscriptItemRendererRegistry {
    TranscriptItemRendererRegistry::new()
        .with_renderer(Arc::new(SubagentNotificationRenderer))
        .with_renderer(Arc::new(TaskNotificationRenderer))
}

/// Build the registry of coding-agent tool renderers for TUI launch.
pub fn coding_tool_renderers() -> ToolRendererRegistry {
    let mut registry = ToolRendererRegistry::new();
    registry.register("bash", Arc::new(BashToolRenderer));
    registry.register("read", Arc::new(ReadToolRenderer));
    registry.register("write", Arc::new(WriteToolRenderer));
    registry.register("edit", Arc::new(EditToolRenderer));
    registry.register("grep", Arc::new(GrepToolRenderer));
    registry.register("glob", Arc::new(GlobToolRenderer));
    registry.register("ls", Arc::new(LsToolRenderer));
    let subagent: Arc<dyn ToolRenderer> = Arc::new(SubagentToolRenderer);
    registry.register("delegate", Arc::clone(&subagent));
    registry.register_namespace("subagent", subagent);
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_tui::tool::{GENERIC_COLLAPSED_LINES, Line, ToolView};
    use loom_tui::{Theme, ToolStatus};
    use serde_json::{Value, json};

    fn lines_text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    struct StubBashRenderer;

    impl ToolRenderer for StubBashRenderer {
        fn render_header(
            &self,
            _name: &str,
            _arguments: &Value,
            theme: &Theme,
            _width: usize,
        ) -> Vec<Line<'static>> {
            vec![Line::from(loom_tui::tool::tool_span("custom-bash", theme))]
        }

        fn render_output(
            &self,
            view: &ToolView<'_>,
            expanded: bool,
            theme: &Theme,
            width: usize,
        ) -> Vec<Line<'static>> {
            helpers::render_generic_output(view, expanded, theme, width)
        }
    }

    #[test]
    fn each_tool_strategy_renders_expected_header_collapse_group_and_approval() {
        let theme = Theme::dark();

        assert_eq!(
            lines_text(&BashToolRenderer.render_header(
                "bash",
                &json!({"command": "ls", "workdir": "src"}),
                &theme,
                80,
            )),
            "(in src) $ ls"
        );
        assert_eq!(
            BashToolRenderer.collapsed_lines("bash"),
            BASH_COLLAPSED_LINES
        );
        assert!(
            BashToolRenderer
                .activity_group("bash", &json!({}))
                .is_none()
        );
        assert_eq!(
            lines_text(
                &BashToolRenderer
                    .render_approval_args("bash", &json!({"command": "echo ok"}), &theme, 80,)
                    .unwrap()
            ),
            "$ echo ok"
        );

        assert_eq!(
            lines_text(&ReadToolRenderer.render_header(
                "read",
                &json!({"path": "lib.rs", "offset": 2, "limit": 10}),
                &theme,
                80,
            )),
            "read lib.rs (offset 2, limit 10)"
        );
        assert_eq!(
            ReadToolRenderer.collapsed_lines("read"),
            GENERIC_COLLAPSED_LINES
        );
        assert_eq!(
            ReadToolRenderer
                .activity_group("read", &json!({"path": "lib.rs"}))
                .unwrap()
                .item_summary,
            "Read lib.rs"
        );
        assert!(
            ReadToolRenderer
                .render_approval_args("read", &json!({"path": "lib.rs"}), &theme, 80)
                .is_none()
        );

        assert_eq!(
            lines_text(&WriteToolRenderer.render_header(
                "write",
                &json!({"path": "a.txt", "content": "hi"}),
                &theme,
                80,
            )),
            "write a.txt"
        );
        assert_eq!(
            WriteToolRenderer.collapsed_lines("write"),
            GENERIC_COLLAPSED_LINES
        );
        assert!(
            WriteToolRenderer
                .activity_group("write", &json!({"path": "a.txt"}))
                .is_none()
        );
        let write_approval = lines_text(
            &WriteToolRenderer
                .render_approval_args(
                    "write",
                    &json!({"path": "a.txt", "content": "hi\n"}),
                    &theme,
                    80,
                )
                .unwrap(),
        );
        assert!(write_approval.contains("path: a.txt"));
        assert!(write_approval.contains("+hi"));
        let plan_approval = lines_text(
            &WriteToolRenderer
                .render_approval_args("write", &json!({"plan": "step 1"}), &theme, 80)
                .unwrap(),
        );
        assert_eq!(plan_approval, "step 1");

        assert_eq!(
            lines_text(&EditToolRenderer.render_header(
                "edit",
                &json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
                &theme,
                80,
            )),
            "edit a.rs"
        );
        assert_eq!(
            EditToolRenderer.collapsed_lines("edit"),
            GENERIC_COLLAPSED_LINES
        );
        assert!(
            EditToolRenderer
                .activity_group("edit", &json!({"path": "a.rs"}))
                .is_none()
        );
        let edit_approval = lines_text(
            &EditToolRenderer
                .render_approval_args(
                    "edit",
                    &json!({"path": "a.rs", "old_string": "old", "new_string": "new"}),
                    &theme,
                    80,
                )
                .unwrap(),
        );
        assert!(edit_approval.contains("-old"));
        assert!(edit_approval.contains("+new"));
        // Write-only payloads are rejected by EditToolRenderer and vice versa.
        assert!(
            EditToolRenderer
                .render_approval_args("edit", &json!({"content": "hi"}), &theme, 80)
                .is_none()
        );
        assert!(
            WriteToolRenderer
                .render_approval_args(
                    "write",
                    &json!({"old_string": "a", "new_string": "b"}),
                    &theme,
                    80,
                )
                .is_none()
        );

        assert_eq!(
            lines_text(&GrepToolRenderer.render_header(
                "grep",
                &json!({"pattern": "fn", "path": "src", "glob": "*.rs"}),
                &theme,
                80,
            )),
            "grep fn src (glob: *.rs)"
        );
        assert_eq!(
            GrepToolRenderer
                .activity_group("grep", &json!({"pattern": "fn"}))
                .unwrap()
                .item_summary,
            "Grep fn"
        );
        assert!(
            GrepToolRenderer
                .render_approval_args("grep", &json!({"pattern": "fn"}), &theme, 80)
                .is_none()
        );

        assert_eq!(
            lines_text(&GlobToolRenderer.render_header(
                "glob",
                &json!({"pattern": "*.rs", "path": "src"}),
                &theme,
                80,
            )),
            "glob *.rs in src"
        );
        assert_eq!(
            GlobToolRenderer
                .activity_group("glob", &json!({"pattern": "*.rs"}))
                .unwrap()
                .item_summary,
            "Glob *.rs"
        );
        assert!(
            GlobToolRenderer
                .render_approval_args("glob", &json!({"pattern": "*.rs"}), &theme, 80)
                .is_none()
        );

        assert_eq!(
            lines_text(
                &LsToolRenderer.render_header("ls", &json!({"path": "crates"}), &theme, 80,)
            ),
            "ls crates"
        );
        assert_eq!(
            LsToolRenderer
                .activity_group("ls", &json!({"path": "crates"}))
                .unwrap()
                .item_summary,
            "Ls crates"
        );
        assert!(
            LsToolRenderer
                .render_approval_args("ls", &json!({"path": "crates"}), &theme, 80)
                .is_none()
        );
    }

    #[test]
    fn overriding_single_tool_renderer_leaves_other_tools_unchanged() {
        let theme = Theme::dark();
        let mut registry = coding_tool_renderers();
        registry.register("bash", Arc::new(StubBashRenderer));

        assert_eq!(
            lines_text(&registry.resolve("bash").render_header(
                "bash",
                &json!({"command": "echo hi"}),
                &theme,
                80,
            )),
            "custom-bash"
        );
        assert_eq!(
            registry.resolve("bash").collapsed_lines("bash"),
            GENERIC_COLLAPSED_LINES
        );

        // Other built-in renderers remain intact.
        let edit_args = json!({"path": "a.rs", "old_string": "old", "new_string": "new"});
        let edit_view = ToolView {
            name: "edit",
            arguments: &edit_args,
            status: ToolStatus::Done,
            output: Some("edited"),
            is_error: false,
            duration_ms: None,
            truncated: false,
            structured_output: None,
            diff_layout: Default::default(),
        };
        let edit_output = lines_text(
            &registry
                .resolve("edit")
                .render_output(&edit_view, false, &theme, 80),
        );
        assert!(edit_output.contains("-old"));
        assert!(edit_output.contains("+new"));
        assert_eq!(
            registry
                .resolve("read")
                .activity_group("read", &json!({"path": "a.rs"}))
                .unwrap()
                .item_summary,
            "Read a.rs"
        );
    }
}
