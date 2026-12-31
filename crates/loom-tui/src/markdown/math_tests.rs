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
