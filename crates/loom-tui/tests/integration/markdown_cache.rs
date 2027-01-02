use loom_tui::{MarkdownCache, Theme, render_markdown};

const STREAMED_DOCUMENT: &str = "\
# Streaming

Intro paragraph with *emphasis* and `code`.

- first list item
- second list item
  - nested item
- [x] task item

> a quote line

```rust
fn main() {
    let value = 42;

    println!(\"{value}\");
}
```

| Col A | Col B |
| --- | --- |
| one | two |
| three | four |

~strikethrough~ after the table.

1. ordered one
2. ordered two
";

#[test]
fn progressive_appends_match_full_render_for_all_prefixes() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    let mut prefix = String::new();
    for ch in STREAMED_DOCUMENT.chars() {
        prefix.push(ch);
        let cached = cache.render(&prefix, 32, &theme);
        let fresh = render_markdown(&prefix, 32, &theme);
        assert_eq!(
            cached,
            fresh,
            "mismatch at prefix length {} ({:?})",
            prefix.len(),
            prefix
        );
    }
}

#[test]
fn progressive_appends_with_narrow_width_match_full_render() {
    let theme = Theme::light();
    let mut cache = MarkdownCache::default();
    let mut prefix = String::new();
    for (step, (index, _)) in STREAMED_DOCUMENT.char_indices().enumerate() {
        prefix.push(STREAMED_DOCUMENT[index..].chars().next().expect("char"));
        if step % 3 != 0 {
            continue;
        }
        let cached = cache.render(&prefix, 18, &theme);
        let fresh = render_markdown(&prefix, 18, &theme);
        assert_eq!(cached, fresh, "mismatch at len {}", prefix.len());
    }
}

#[test]
fn cache_matches_render_for_fences_tables_lists_and_appends() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    let doc = STREAMED_DOCUMENT;
    let mut end = 0usize;
    let mut positions = Vec::new();
    for (index, _) in doc.char_indices() {
        if index % 11 == 0 {
            positions.push(index);
        }
        end = index;
    }
    positions.push(end + 1);
    for position in positions {
        if !doc.is_char_boundary(position) {
            continue;
        }
        let partial = &doc[..position];
        assert_eq!(
            cache.render(partial, 36, &theme),
            render_markdown(partial, 36, &theme),
            "mismatch at {position}"
        );
    }
}

#[test]
fn appending_after_committed_blocks_reuses_cache_and_matches() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    let first = "First paragraph.\n\nSecond paragraph.\n";
    let rendered = cache.render(first, 40, &theme);
    assert_eq!(rendered, render_markdown(first, 40, &theme));
    // Repeated render of the exact same source hits the cache path.
    assert_eq!(cache.render(first, 40, &theme), rendered);

    let extended = format!("{first}\nThird paragraph.\n");
    assert_eq!(
        cache.render(&extended, 40, &theme),
        render_markdown(&extended, 40, &theme)
    );
    let appended = format!("{extended}\n\\**fourth**\n");
    assert_eq!(
        cache.render(&appended, 40, &theme),
        render_markdown(&appended, 40, &theme)
    );
}

#[test]
fn width_change_rebuilds_cache() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    let doc = "alpha beta gamma delta epsilon\n\nsecond block with words";
    let wide = cache.render(doc, 60, &theme);
    assert_eq!(wide, render_markdown(doc, 60, &theme));
    let narrow = cache.render(doc, 12, &theme);
    assert_eq!(narrow, render_markdown(doc, 12, &theme));
    assert_ne!(wide, narrow);
    let wide_again = cache.render(doc, 60, &theme);
    assert_eq!(wide_again, render_markdown(doc, 60, &theme));
}

#[test]
fn theme_change_rebuilds_cache() {
    let dark = Theme::dark();
    let light = Theme::light();
    let doc = "Heading\n\n```rust\nfn main() {}\n```\n\n- item";
    let mut cache = MarkdownCache::new();
    let dark_lines = cache.render(doc, 40, &dark);
    assert_eq!(dark_lines, render_markdown(doc, 40, &dark));
    let light_lines = cache.render(doc, 40, &light);
    assert_eq!(light_lines, render_markdown(doc, 40, &light));
    assert_ne!(dark_lines, light_lines);
}

#[test]
fn shrink_and_replacement_reset_cache() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    let long = "one two three four five\n\nsecond block here\n\nthird block";
    let full = cache.render(long, 30, &theme);
    assert_eq!(full, render_markdown(long, 30, &theme));

    let shorter = &long[..long.find("\n\n").unwrap()];
    assert_eq!(
        cache.render(shorter, 30, &theme),
        render_markdown(shorter, 30, &theme)
    );

    let replacement = "completely different **content**\n\n- with a list";
    assert_eq!(
        cache.render(replacement, 30, &theme),
        render_markdown(replacement, 30, &theme)
    );

    // Growing a replaced source still matches.
    let grown = format!("{replacement}\n\nmore text");
    assert_eq!(
        cache.render(&grown, 30, &theme),
        render_markdown(&grown, 30, &theme)
    );
}

#[test]
fn link_reference_definition_keeps_equality() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    let steps = [
        "See [the docs][docs] for details.\n\n",
        "See [the docs][docs] for details.\n\n[docs]: https://example.com\n",
        "See [the docs][docs] for details.\n\n[docs]: https://example.com/docs\n\nTail.",
    ];
    for step in steps {
        assert_eq!(
            cache.render(step, 40, &theme),
            render_markdown(step, 40, &theme)
        );
    }
}

#[test]
fn empty_stream_and_whitespace_match() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    assert!(cache.render("", 20, &theme).is_empty());
    assert!(cache.render("  \n", 20, &theme).is_empty());
    assert_eq!(
        cache.render("word", 20, &theme),
        render_markdown("word", 20, &theme)
    );
}

#[test]
fn streaming_open_code_fence_matches_full_render_across_deltas() {
    let theme = Theme::dark();
    let mut cache = MarkdownCache::new();
    let doc = "Intro.\n\n```rust\n/* multi\n   line */\npub fn demo(x: usize) -> usize {\n    let s = \"ok\";\n    x + 1\n}\n```\n\nDone.";
    let mut prefix = String::new();
    for ch in doc.chars() {
        prefix.push(ch);
        assert_eq!(
            cache.render_streaming(&prefix, false, 48, &theme),
            render_markdown(
                loom_tui::markdown::trim_partial_closing_fences(&prefix),
                48,
                &theme
            ),
            "mismatch at len {}",
            prefix.len()
        );
    }
    assert_eq!(
        cache.render_streaming(doc, true, 48, &theme),
        render_markdown(doc, 48, &theme)
    );
}
