mod common;

use common::{assert_fits, assert_no_control, line_text, lines_to_text};
use loom_tui::tool::{render_output_text, tool_span};
use loom_tui::{
    GenericToolRenderer, Theme, ToolOutputRender, ToolRenderer, ToolRendererRegistry, ToolStatus,
    ToolView, render_tool, render_tool_call, render_tool_output, render_tool_with,
};
use ratatui::text::Line;
use serde_json::{Value, json};
use std::sync::Arc;

struct TestRenderer {
    tag: &'static str,
    collapsed: usize,
    marker: Option<&'static str>,
}

impl TestRenderer {
    fn new(tag: &'static str) -> Self {
        Self {
            tag,
            collapsed: 4,
            marker: None,
        }
    }

    fn with_collapsed(mut self, collapsed: usize) -> Self {
        self.collapsed = collapsed;
        self
    }

    fn with_marker(mut self, marker: &'static str) -> Self {
        self.marker = Some(marker);
        self
    }
}

impl ToolRenderer for TestRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        _width: usize,
    ) -> Vec<Line<'static>> {
        let mut spans = vec![tool_span(format!("{}:{name}", self.tag), theme)];
        if let Some(label) = arguments.get("label").and_then(Value::as_str) {
            spans.push(loom_tui::tool::dim_span(format!(" {label}"), theme));
        }
        vec![Line::from(spans)]
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from(vec![tool_span(
            format!("[{}]", self.tag),
            theme,
        )])];
        lines.extend(render_output_text(
            view,
            expanded,
            self.collapsed,
            theme,
            width,
        ));
        lines
    }

    fn collapsed_lines(&self, _name: &str) -> usize {
        self.collapsed
    }

    fn child_session_id(&self, _tool_name: &str, output: &str) -> Option<String> {
        let marker = self.marker?;
        output.lines().rev().find_map(|line| {
            line.strip_prefix(marker)
                .map(|rest| rest.trim().to_string())
                .filter(|id| !id.is_empty())
        })
    }
}

fn registry() -> ToolRendererRegistry {
    let mut registry = ToolRendererRegistry::new();
    registry.register("exact", Arc::new(TestRenderer::new("exact")));
    registry.register(
        "alpha:tool",
        Arc::new(TestRenderer::new("exact-namespaced")),
    );
    registry.register_namespace("alpha", Arc::new(TestRenderer::new("alpha")));
    registry.register_namespace("alpha/sub", Arc::new(TestRenderer::new("alpha-sub")));
    registry.register_namespace("beta", Arc::new(TestRenderer::new("beta")));
    registry
}

#[test]
fn generic_call_headers_show_name_and_compact_json() {
    let theme = Theme::dark();

    let custom = render_tool_call("custom_tool", &json!({"query": "files"}), &theme, 80);
    assert_eq!(lines_to_text(&custom), "custom_tool {\"query\":\"files\"}");
    assert_eq!(custom[0].spans[0].style, theme.tool);
    assert_eq!(custom[0].spans[1].content, " ");

    let empty = render_tool_call("empty_tool", &json!({}), &theme, 80);
    assert_eq!(lines_to_text(&empty), "empty_tool");
    let null = render_tool_call("null_tool", &Value::Null, &theme, 80);
    assert_eq!(lines_to_text(&null), "null_tool");

    let generic = render_tool_call("nested_tool", &json!({"a": [1, 2], "b": true}), &theme, 80);
    assert_eq!(
        lines_to_text(&generic),
        "nested_tool {\"a\":[1,2],\"b\":true}"
    );
}

#[test]
fn call_header_wraps_to_width_and_sanitizes() {
    let theme = Theme::dark();
    let lines = render_tool_call(
        "echo_tool",
        &json!({"text": "echo this is a long argument that must wrap across rows"}),
        &theme,
        20,
    );
    assert_fits(&lines, 20);
    assert!(lines.len() > 1);
    let wrapped = lines_to_text(&lines);
    assert!(wrapped.starts_with("echo_tool"), "{wrapped}");
    assert!(wrapped.contains("\"text\""), "{wrapped}");

    let dirty = render_tool_call(
        "noisy\u{1b}[31mname\u{1b}[0m",
        &json!({"text": "value \u{1b}[31mred\u{1b}[0m\u{1b}]0;title\u{07}"}),
        &theme,
        80,
    );
    assert_no_control(&dirty);
    let text = lines_to_text(&dirty);
    assert!(text.starts_with("noisyname"), "{text}");
    assert!(text.contains("value "), "{text}");
}

#[test]
fn generic_output_collapses_after_four_lines_and_expands() {
    let theme = Theme::dark();
    let args = json!({"query": "demo"});
    let output = (0..10)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");

    let collapsed = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: &output,
        is_error: false,
        duration_ms: None,
        expanded: false,
        theme: &theme,
        width: 80,
    });
    assert_eq!(
        lines_to_text(&collapsed),
        "line 0\nline 1\nline 2\nline 3\n… 6 more lines (click or Ctrl+O to expand)"
    );
    let summary = collapsed.last().expect("summary");
    assert_eq!(summary.style.fg, theme.dim.fg);
    assert!(summary.spans.iter().all(|span| span.style == theme.dim));

    let expanded = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: &output,
        is_error: false,
        duration_ms: None,
        expanded: true,
        theme: &theme,
        width: 80,
    });
    assert_eq!(expanded.len(), 10);
    assert!(lines_to_text(&expanded).ends_with("line 9"));
}

#[test]
fn expanded_output_has_line_cap() {
    let theme = Theme::dark();
    let args = json!({"query": "many"});
    let output = (0..450)
        .map(|index| format!("row {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let lines = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: &output,
        is_error: false,
        duration_ms: None,
        expanded: true,
        theme: &theme,
        width: 80,
    });
    assert_eq!(lines.len(), 401);
    assert_eq!(line_text(&lines[399]), "row 399");
    assert_eq!(line_text(&lines[400]), "… 50 more lines (truncated)");
    assert_eq!(lines[400].style.fg, theme.dim.fg);
}

#[test]
fn error_output_is_styled_and_metadata_reports_error_and_duration() {
    let theme = Theme::dark();
    let args = json!({"query": "boom"});
    let lines = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: "boom\nsecond",
        is_error: true,
        duration_ms: Some(42),
        expanded: false,
        theme: &theme,
        width: 80,
    });
    assert_eq!(lines_to_text(&lines), "error: boom\nsecond\nerror · 42 ms");
    let first = &lines[0];
    assert!(first.spans.iter().all(|span| span.style == theme.error));
    assert_eq!(line_text(&lines[1]), "second");
    assert_eq!(lines[1].style, theme.error);
    let meta = lines.last().expect("metadata");
    assert_eq!(meta.spans[0].content, "error");
    assert_eq!(meta.spans[0].style, theme.error);
    let duration_span = meta
        .spans
        .iter()
        .find(|span| span.content.contains("42 ms"))
        .expect("duration span");
    assert_eq!(duration_span.style.fg, theme.dim.fg);
}

#[test]
fn duration_without_error_renders_dim_metadata() {
    let theme = Theme::dark();
    let args = json!({"query": "ok"});
    let lines = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: "ok",
        is_error: false,
        duration_ms: Some(7),
        expanded: false,
        theme: &theme,
        width: 80,
    });
    assert_eq!(lines_to_text(&lines), "ok\n7 ms");
    let meta = lines.last().unwrap();
    assert!(meta.spans.iter().all(|span| span.style.fg == theme.dim.fg));
}

#[test]
fn empty_output_adds_nothing() {
    let theme = Theme::dark();
    let args = json!({"query": "src"});
    assert!(
        render_tool_output(ToolOutputRender {
            name: "custom_tool",
            arguments: &args,
            output: "",
            is_error: false,
            duration_ms: None,
            expanded: false,
            theme: &theme,
            width: 80,
        })
        .is_empty()
    );
    assert!(
        render_tool_output(ToolOutputRender {
            name: "custom_tool",
            arguments: &args,
            output: "\n\n",
            is_error: false,
            duration_ms: None,
            expanded: false,
            theme: &theme,
            width: 80,
        })
        .is_empty()
    );
    // Error with empty output still reports the error metadata line.
    let error = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: "",
        is_error: true,
        duration_ms: None,
        expanded: false,
        theme: &theme,
        width: 80,
    });
    assert_eq!(lines_to_text(&error), "error");
}

#[test]
fn output_lines_wrap_and_keep_style() {
    let theme = Theme::dark();
    let args = json!({"query": "long"});
    let long = "x".repeat(95);
    let lines = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: &long,
        is_error: false,
        duration_ms: None,
        expanded: true,
        theme: &theme,
        width: 20,
    });
    assert_eq!(lines.len(), 5);
    assert_fits(&lines, 20);
    assert!(lines.iter().all(|line| line.style == theme.base));
    let rejoined: String = lines.iter().map(line_text).collect();
    assert_eq!(rejoined, long);

    let err_lines = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: &long,
        is_error: true,
        duration_ms: None,
        expanded: true,
        theme: &theme,
        width: 20,
    });
    let first = &err_lines[0];
    assert!(first.style == theme.error);
    assert!(first.spans.iter().all(|span| span.style == theme.error));
    assert_fits(&err_lines, 20);
}

#[test]
fn output_sanitizes_escapes_and_tabs() {
    let theme = Theme::dark();
    let args = json!({"query": "dirty"});
    let lines = render_tool_output(ToolOutputRender {
        name: "custom_tool",
        arguments: &args,
        output: "a\tb \x1b[31mred\x1b[0m\x1b]0;title\x07",
        is_error: false,
        duration_ms: None,
        expanded: true,
        theme: &theme,
        width: 80,
    });
    assert_no_control(&lines);
    assert_eq!(lines_to_text(&lines), "a    b red");
}

#[test]
fn render_tool_combines_generic_header_and_output() {
    let theme = Theme::dark();
    let args = json!({"message": "hi"});
    let output = "hi\n";
    let view = ToolView {
        name: "echo_tool",
        arguments: &args,
        status: ToolStatus::Done,
        output: Some(output),
        is_error: false,
        duration_ms: Some(5),
        truncated: false,
        structured_output: None,
        diff_layout: Default::default(),
    };
    let lines = render_tool(&view, false, &theme, 80);
    assert_eq!(
        lines_to_text(&lines),
        "echo_tool {\"message\":\"hi\"}\nhi\n5 ms"
    );

    let running = ToolView {
        status: ToolStatus::Running,
        output: None,
        duration_ms: None,
        ..view
    };
    let lines = render_tool(&running, false, &theme, 80);
    assert_eq!(lines_to_text(&lines), "echo_tool {\"message\":\"hi\"}");

    let empty = ToolView {
        output: Some(""),
        status: ToolStatus::Done,
        duration_ms: None,
        ..view
    };
    assert_eq!(
        lines_to_text(&render_tool(&empty, false, &theme, 80)),
        "echo_tool {\"message\":\"hi\"}"
    );

    let truncated = ToolView {
        truncated: true,
        duration_ms: None,
        ..view
    };
    let lines = render_tool(&truncated, false, &theme, 80);
    assert_eq!(
        lines_to_text(&lines),
        "echo_tool {\"message\":\"hi\"}\nhi\n… output truncated"
    );
    assert_eq!(lines.last().unwrap().style.fg, theme.dim.fg);
}

#[test]
fn render_tool_collapses_by_default_and_expands_on_request() {
    let theme = Theme::dark();
    let args = json!({"path": "a"});
    let output = (0..8)
        .map(|index| index.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let view = ToolView {
        name: "custom_tool",
        arguments: &args,
        status: ToolStatus::Done,
        output: Some(&output),
        is_error: false,
        duration_ms: None,
        truncated: false,
        structured_output: None,
        diff_layout: Default::default(),
    };
    assert_eq!(
        lines_to_text(&render_tool(&view, false, &theme, 80)),
        "custom_tool {\"path\":\"a\"}\n0\n1\n2\n3\n… 4 more lines (click or Ctrl+O to expand)"
    );
    assert_eq!(
        lines_to_text(&render_tool(&view, true, &theme, 80)),
        "custom_tool {\"path\":\"a\"}\n0\n1\n2\n3\n4\n5\n6\n7"
    );
}

#[test]
fn registry_resolves_exact_then_longest_namespace_then_generic() {
    let registry = registry();
    assert_eq!(registry.resolve("exact").collapsed_lines("exact"), 4);
    let header = |name: &str| {
        let args = json!({"label": "row"});
        lines_to_text(
            &registry
                .resolve(name)
                .render_header(name, &args, &Theme::dark(), 80),
        )
    };
    assert_eq!(header("exact"), "exact:exact row");
    // Exact registration wins over a matching namespace.
    assert_eq!(header("alpha:tool"), "exact-namespaced:alpha:tool row");
    assert_eq!(header("alpha:other"), "alpha:alpha:other row");
    assert_eq!(header("alpha/sub:tool"), "alpha-sub:alpha/sub:tool row");
    assert_eq!(header("alpha/sub/tool"), "alpha-sub:alpha/sub/tool row");
    assert_eq!(header("beta:tool"), "beta:beta:tool row");
    // Namespace prefixes must end at a separator and carry a tool name.
    assert_eq!(header("alphabet:tool"), "alphabet:tool {\"label\":\"row\"}");
    assert_eq!(header("alpha:"), "alpha: {\"label\":\"row\"}");
    assert_eq!(header("alpha:tool:extra"), "alpha:alpha:tool:extra row");
    assert_eq!(header("unknown"), "unknown {\"label\":\"row\"}");
}

#[test]
fn registry_uses_custom_renderers_for_header_output_and_collapse_limit() {
    let theme = Theme::dark();
    let mut registry = ToolRendererRegistry::new();
    registry.register(
        "custom",
        Arc::new(TestRenderer::new("custom").with_collapsed(2)),
    );
    let args = json!({"label": "Paris"});
    let output = "one\ntwo\nthree\nfour";
    let view = ToolView {
        name: "custom",
        arguments: &args,
        status: ToolStatus::Done,
        output: Some(output),
        is_error: false,
        duration_ms: None,
        truncated: true,
        structured_output: None,
        diff_layout: Default::default(),
    };
    let renderer = registry.resolve("custom");
    assert_eq!(renderer.collapsed_lines("custom"), 2);
    let lines = render_tool_with(renderer, &view, false, &theme, 80);
    assert_eq!(
        lines_to_text(&lines),
        "custom:custom Paris\n[custom]\none\ntwo\n… 2 more lines (click or Ctrl+O to expand)\n… output truncated"
    );
    let expanded = render_tool_with(renderer, &view, true, &theme, 80);
    assert_eq!(
        lines_to_text(&expanded),
        "custom:custom Paris\n[custom]\none\ntwo\nthree\nfour\n… output truncated"
    );

    // Unregistered tools still use the generic renderer and header shape.
    let unknown = registry.resolve("mystery");
    let unknown_view = ToolView {
        name: "mystery",
        ..view
    };
    let lines = render_tool_with(unknown, &unknown_view, false, &theme, 80);
    assert_eq!(
        lines_to_text(&lines),
        "mystery {\"label\":\"Paris\"}\none\ntwo\nthree\nfour\n… output truncated"
    );
}

#[test]
fn registry_generic_fallback_can_be_replaced() {
    let theme = Theme::dark();
    let mut registry = registry();
    registry.set_generic(Arc::new(TestRenderer::new("fallback")));
    let args = json!({"label": "x"});
    let header = lines_to_text(
        &registry
            .resolve("unknown")
            .render_header("unknown", &args, &theme, 80),
    );
    assert_eq!(header, "fallback:unknown x");
    assert_eq!(
        lines_to_text(
            &registry
                .resolve("exact")
                .render_header("exact", &args, &theme, 80,)
        ),
        "exact:exact x"
    );

    // The default registry falls back to the generic renderer.
    let generic = GenericToolRenderer;
    assert_eq!(
        lines_to_text(&generic.render_header("unknown", &args, &theme, 80)),
        "unknown {\"label\":\"x\"}"
    );
}

#[test]
fn child_session_id_comes_only_from_registered_renderer_hook() {
    let mut registry = ToolRendererRegistry::new();
    registry.register(
        "delegating",
        Arc::new(TestRenderer::new("worker").with_marker("child: ")),
    );
    registry.register_namespace(
        "team",
        Arc::new(TestRenderer::new("team").with_marker("worker session: ")),
    );
    let output = "started\nchild: child-one\nchild: child-two\n";
    assert_eq!(
        registry.child_session_id("delegating", output).as_deref(),
        Some("child-two")
    );
    assert_eq!(
        registry
            .child_session_id("team:run", "worker session: child-team")
            .as_deref(),
        Some("child-team")
    );
    // Non-matching markers, empty ids, and unregistered tools expose nothing.
    assert_eq!(
        registry.child_session_id("delegating", "worker session: nope"),
        None
    );
    assert_eq!(registry.child_session_id("delegating", "child:   "), None);
    assert_eq!(
        registry.child_session_id("plain_tool", "child: hidden"),
        None
    );
}
