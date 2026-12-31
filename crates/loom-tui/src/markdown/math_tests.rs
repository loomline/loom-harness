use super::*;

#[test]
fn renders_superscripts_subscripts_and_fallback() {
    assert_eq!(render_inline_math("x^2 + y_0"), "x² + y₀");
    assert_eq!(render_inline_math("a^{n+1} + b_{i-1}"), "aⁿ⁺¹ + bᵢ₋₁");
    assert_eq!(render_inline_math("x^{Q}"), "x^(Q)");
    assert_eq!(render_inline_math("x_{Z}"), "x_(Z)");
}

#[test]
fn renders_greek_and_operators() {
    assert_eq!(
        render_inline_math(r"\alpha + \beta \leq \Gamma \cdot \infty"),
        "α + β ≤ Γ · ∞"
    );
    assert_eq!(
        render_inline_math(r"\sum_{i=1}^{n} x_i \neq \emptyset"),
        "∑ᵢ₌₁ⁿ xᵢ ≠ ∅"
    );
    assert_eq!(
        render_inline_math(r"\forall x \in A \Rightarrow x \subseteq B"),
        "∀ x ∈ A ⇒ x ⊆ B"
    );
    assert_eq!(
        render_inline_math(r"\nabla f \approx \partial y \pm 1 \times 2 \div 3"),
        "∇ f ≈ ∂ y ± 1 × 2 ÷ 3"
    );
    assert_eq!(
        render_inline_math(r"\dots \cdots \ldots \degree \to \rightarrow \leftrightarrow"),
        "… ⋯ … ° → → ↔"
    );
}

#[test]
fn renders_fractions_inline_and_stacked_display() {
    assert_eq!(render_inline_math(r"\frac{a}{b}"), "a/b");
    assert_eq!(render_inline_math(r"\frac{a+b}{c-d}"), "(a+b)/(c-d)");

    let stacked = render_display_math(r"\frac{a+b}{c}", 40);
    assert_eq!(stacked, vec!["a+b", "───", " c"]);

    let narrow = render_display_math(r"\frac{alpha+beta}{gamma}", 6);
    assert_eq!(narrow, vec!["(alpha+beta)/gamma"]);
}

#[test]
fn renders_sqrt_text_and_left_right_cleanup() {
    assert_eq!(render_inline_math(r"\sqrt{x}"), "√x");
    assert_eq!(render_inline_math(r"\sqrt{x+1}"), "√(x+1)");
    assert_eq!(
        render_inline_math(r"\left( \frac{1}{2} \right) \text{ units}"),
        "( 1/2 )  units"
    );
    assert_eq!(
        render_inline_math(r"\mathrm{sin}(x) + \mathbf{v}"),
        "sin(x) + v"
    );
}

#[test]
fn rejects_shell_vars_prices_and_invalid_delimiters() {
    for input in [
        "echo $HOME",
        "cost is $100 today",
        "var $FOO_BAR and $1",
        "path $HOME/$PATH",
        "pricing $3/$15/1M",
        "bad $ a + b $ spacing",
        "trailing $x $",
        "two numbers $10$20",
        "escaped \\$x$",
        "in code `$x^2$`",
        "```\n$x^2$\n$$y^2$$\n```",
        "link [text](https://example.com/$a$b)",
    ] {
        let scan = scan_math(input);
        assert!(
            scan.spans.is_empty(),
            "expected no math spans in {input:?}, got {:?}",
            scan.spans
        );
    }
}

#[test]
fn scans_inline_and_display_delimiters_and_tracks_pending_display() {
    let scan = scan_math(r"Inline $x^2$, paren \(y_1\), block $$a+b$$, bracket \[c/d\].");
    assert_eq!(scan.spans.len(), 4);
    assert_eq!(scan.spans[0].kind, MathKind::Inline);
    assert_eq!(scan.spans[0].latex, "x^2");
    assert_eq!(scan.spans[1].kind, MathKind::Inline);
    assert_eq!(scan.spans[1].latex, "y_1");
    assert_eq!(scan.spans[2].kind, MathKind::Display);
    assert_eq!(scan.spans[2].latex, "a+b");
    assert_eq!(scan.spans[3].kind, MathKind::Display);
    assert_eq!(scan.spans[3].latex, "c/d");
    assert_eq!(scan.pending_display_start, None);

    assert_eq!(pending_display_start("prefix $$\n\\frac{1}{2}"), Some(7));
    assert_eq!(pending_display_start(r"prefix \[ x^2"), Some(7));
    assert_eq!(pending_display_start("```\n$$\nunclosed"), None);
}

#[test]
fn enforces_max_math_span_bytes() {
    let huge = format!("${}$", "x".repeat(MAX_MATH_SPAN_BYTES + 10));
    assert!(scan_math(&huge).spans.is_empty());
}

#[test]
fn guards_braceless_recursive_commands_against_stack_overflow() {
    let nested_frac = r"\frac".repeat(2000);
    let nested_sqrt = r"\sqrt".repeat(2000);
    let parsed_frac = Parser::new(&nested_frac).parse_seq(false);
    let parsed_sqrt = Parser::new(&nested_sqrt).parse_seq(false);
    assert!(!render_inline_nodes(&parsed_frac, 0).is_empty());
    assert!(!render_inline_nodes(&parsed_sqrt, 0).is_empty());
    assert!(!render_display_nodes(&parsed_frac, 40, 0).lines.is_empty());
    assert!(!render_display_nodes(&parsed_sqrt, 40, 0).lines.is_empty());

    // Inputs just under MAX_MATH_SPAN_BYTES still enter the parser directly.
    let bounded_frac = r"\frac".repeat(800);
    let bounded_sqrt = r"\sqrt".repeat(800);
    assert!(bounded_frac.len() <= MAX_MATH_SPAN_BYTES);
    assert!(bounded_sqrt.len() <= MAX_MATH_SPAN_BYTES);
    let _ = render_inline_math(&bounded_frac);
    let _ = render_inline_math(&bounded_sqrt);
    let _ = render_display_math(&bounded_frac, 40);
    let _ = render_display_math(&bounded_sqrt, 40);
}

#[test]
fn direct_render_caps_oversized_math_and_sanitizes_control_chars() {
    let oversized = format!(
        "a\x1b[31m\nb\r\t{}",
        r"\frac{1}{2}".repeat(MAX_MATH_SPAN_BYTES / 8)
    );
    assert!(oversized.len() > MAX_MATH_SPAN_BYTES);

    let inline = render_inline_math(&oversized);
    assert!(!inline.contains('\x1b'));
    assert!(!inline.contains('\n'));
    assert!(!inline.contains('\r'));
    assert!(!inline.contains('\t'));
    assert!(inline.starts_with("a[31m b  \\frac{1}{2}"));

    let display = render_display_math(&oversized, 40);
    assert_eq!(display.len(), 1);
    assert!(!display[0].contains('\x1b'));
    assert!(!display[0].contains('\n'));
    assert!(display[0].starts_with("a[31m b  \\frac{1}{2}"));
}

#[test]
fn render_depth_cap_stops_deep_ast_recursion() {
    let mut node = Node::Text("x".to_string());
    for _ in 0..(MAX_RENDER_DEPTH + 20) {
        node = Node::Group(vec![node]);
    }
    let _ = render_inline_nodes(std::slice::from_ref(&node), 0);
    let _ = render_display_nodes(std::slice::from_ref(&node), 40, 0);
}
