use super::*;

#[test]
fn mermaid_mode_parse_and_as_str_roundtrip() {
    assert_eq!(MermaidRenderMode::default(), MermaidRenderMode::On);
    for (input, expected) in [
        ("off", MermaidRenderMode::Off),
        ("OFF", MermaidRenderMode::Off),
        ("on", MermaidRenderMode::On),
        ("streaming", MermaidRenderMode::Streaming),
        ("STREAM", MermaidRenderMode::Streaming),
    ] {
        let mode = MermaidRenderMode::parse(input).expect("valid mode");
        assert_eq!(mode, expected);
        assert_eq!(MermaidRenderMode::parse(mode.as_str()), Some(mode));
    }
    assert_eq!(MermaidRenderMode::parse("invalid"), None);
}

#[test]
fn renders_flowchart_top_down_and_left_right() {
    let td = "flowchart TD\n  A[Start] -->|go| B{Check}\n  B --> C(Done)";
    let MermaidRender::Diagram(lines) = render_mermaid(td, 60) else {
        panic!("expected rendered TD flowchart");
    };
    let joined = lines.join("\n");
    assert!(joined.contains("┌"), "{joined}");
    assert!(joined.contains("Start"), "{joined}");
    assert!(joined.contains("◇ Check ◇"), "{joined}");
    assert!(joined.contains("╭"), "{joined}");
    assert!(joined.contains("▼"), "{joined}");
    assert!(joined.contains("go"), "{joined}");

    let lr = "graph LR\n  A[One] --> B[Two] -.-> C[Three]";
    let MermaidRender::Diagram(lr_lines) = render_mermaid(lr, 60) else {
        panic!("expected rendered LR flowchart");
    };
    let lr_joined = lr_lines.join("\n");
    assert!(lr_joined.contains("──"), "{lr_joined}");
    assert!(lr_joined.contains("▶"), "{lr_joined}");
    assert!(lr_joined.contains("┄"), "{lr_joined}");
}

#[test]
fn renders_branching_flowchart_with_clean_bus_connectors() {
    let branch = "flowchart TD\n  A[Root] --> B[Left]\n  A --> C[Right]\n  B --> D[End]\n  C --> D";
    let MermaidRender::Diagram(lines) = render_mermaid(branch, 60) else {
        panic!("expected branching flowchart");
    };
    let joined = lines.join("\n");
    assert!(joined.contains("Root"), "{joined}");
    assert!(joined.contains("Left"), "{joined}");
    assert!(joined.contains("Right"), "{joined}");
    assert!(joined.contains("End"), "{joined}");
    assert!(joined.contains('▼'), "{joined}");
    assert!(joined.contains('─'), "{joined}");
}

#[test]
fn renders_sequence_diagram_with_lifelines_and_arrows() {
    let seq = "\
sequenceDiagram
  participant A as Alice
  participant B as Bob
  A->>B: Hello
  B-->>A: Hi back
";
    let MermaidRender::Diagram(lines) = render_mermaid(seq, 60) else {
        panic!("expected rendered sequence diagram");
    };
    let joined = lines.join("\n");
    assert!(joined.contains("Alice"), "{joined}");
    assert!(joined.contains("Bob"), "{joined}");
    assert!(joined.contains("│"), "{joined}");
    assert!(joined.contains("▶"), "{joined}");
    assert!(joined.contains("◀"), "{joined}");
    assert!(joined.contains("Hello"), "{joined}");
    assert!(joined.contains("Hi back"), "{joined}");
}

#[test]
fn renders_state_diagram_with_start_and_end_markers() {
    let state = "\
stateDiagram-v2
  [*] --> Idle
  Idle --> Active : start
  Active --> [*]
";
    let MermaidRender::Diagram(lines) = render_mermaid(state, 60) else {
        panic!("expected rendered state diagram");
    };
    let joined = lines.join("\n");
    assert!(joined.contains('●'), "{joined}");
    assert!(joined.contains('◉'), "{joined}");
    assert!(joined.contains("Idle"), "{joined}");
    assert!(joined.contains("Active"), "{joined}");
    assert!(joined.contains("start"), "{joined}");
}

#[test]
fn falls_back_gracefully_for_unsupported_malformed_or_too_wide() {
    let pie = "pie title Pets\n  \"Dogs\" : 386";
    assert_eq!(
        render_mermaid(pie, 60),
        MermaidRender::Fallback("unsupported diagram type")
    );
    let malformed = "flowchart TD\n  %% only comments";
    assert_eq!(
        render_mermaid(malformed, 60),
        MermaidRender::Fallback("malformed diagram")
    );
    let wide = "flowchart LR\n  A[Very Long Source Label] --> B[Very Long Target Label]";
    assert_eq!(
        render_mermaid(wide, 20),
        MermaidRender::Fallback("too wide")
    );
}

#[test]
fn builtin_transform_respects_off_on_and_streaming_modes() {
    let closed = "```mermaid\nflowchart TD\n  A[One] --> B[Two]\n```\n";
    let unclosed = "```mermaid\nflowchart TD\n  A[One] --> B[Two]\n";

    let off = BuiltinMermaidTransform::new(MermaidRenderMode::Off);
    assert_eq!(off.transform(closed), closed);

    let on = BuiltinMermaidTransform::new(MermaidRenderMode::On);
    let on_closed = on.transform(closed);
    assert!(on_closed.contains("mermaid-diagram"), "{on_closed}");
    assert!(on_closed.contains("One"), "{on_closed}");
    assert_eq!(on.transform(unclosed), unclosed);

    let streaming = BuiltinMermaidTransform::new(MermaidRenderMode::Streaming);
    let streaming_out = streaming.transform(unclosed);
    assert!(streaming_out.contains("mermaid-diagram"), "{streaming_out}");
    assert!(streaming_out.contains("▼"), "{streaming_out}");
}

#[test]
fn unsupported_mermaid_transform_emits_notice_and_source_fence() {
    let gantt = "```mermaid\ngantt\n  title Schedule\n```\n";
    let on = BuiltinMermaidTransform::new(MermaidRenderMode::On);
    let out = on.transform(gantt);
    assert!(
        out.contains("[mermaid: unsupported diagram type; showing source]"),
        "{out}"
    );
    assert!(out.contains("```mermaid\ngantt"), "{out}");
}

#[test]
fn sequence_diagram_rejects_more_than_max_messages() {
    let mut seq = String::from("sequenceDiagram\n  participant A\n  participant B\n");
    for i in 0..=128 {
        seq.push_str(&format!("  A->>B: msg {i}\n"));
    }
    assert_eq!(
        render_mermaid(&seq, 80),
        MermaidRender::Fallback("too many messages")
    );
}
