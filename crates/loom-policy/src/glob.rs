//! Minimal hand-written glob matcher so permission rules can match shell
//! commands and file paths without pulling in a dependency. Command patterns
//! treat `*` as free text (it crosses `/`), while path patterns treat `/` as a
//! segment boundary unless doubled as `**`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobMode {
    /// Shell commands: `*` matches any sequence (including `/`), `?` one char.
    Command,
    /// File paths: `*` stays within one segment, `?` one non-`/` char, `**`
    /// crosses segments (`**/` also matches zero segments).
    Path,
}

#[derive(Debug, Clone, Copy)]
enum Token {
    Literal(char),
    AnyChar { allow_slash: bool },
    Star { crosses_slash: bool },
    DoubleStar,
    DoubleStarSlash,
}

fn parse_pattern(pattern: &str, mode: GlobMode) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '\\' => {
                if index + 1 < chars.len() {
                    tokens.push(Token::Literal(chars[index + 1]));
                    index += 2;
                } else {
                    // A trailing lone backslash matches a literal backslash.
                    tokens.push(Token::Literal('\\'));
                    index += 1;
                }
            }
            '?' => {
                tokens.push(Token::AnyChar {
                    allow_slash: mode == GlobMode::Command,
                });
                index += 1;
            }
            '*' => {
                let is_double =
                    mode == GlobMode::Path && index + 1 < chars.len() && chars[index + 1] == '*';
                if is_double {
                    // Collapse any run of stars into one `**` token.
                    let mut end = index + 2;
                    while end < chars.len() && chars[end] == '*' {
                        end += 1;
                    }
                    if end < chars.len() && chars[end] == '/' {
                        tokens.push(Token::DoubleStarSlash);
                        index = end + 1;
                    } else {
                        tokens.push(Token::DoubleStar);
                        index = end;
                    }
                } else {
                    tokens.push(Token::Star {
                        crosses_slash: mode == GlobMode::Command,
                    });
                    index += 1;
                }
            }
            ch => {
                tokens.push(Token::Literal(ch));
                index += 1;
            }
        }
    }
    tokens
}

pub(crate) fn glob_match(pattern: &str, text: &str, mode: GlobMode) -> bool {
    let tokens = parse_pattern(pattern, mode);
    let token_count = tokens.len();
    // `**/` needs a second state to distinguish "at a segment boundary" (ready
    // to skip or consume a whole segment) from "mid-segment" (must reach the
    // next `/` before leaving the token).
    let mut loop_nodes = vec![usize::MAX; token_count];
    let mut node_count = token_count + 1;
    for (index, token) in tokens.iter().enumerate() {
        if matches!(token, Token::DoubleStarSlash) {
            loop_nodes[index] = node_count;
            node_count += 1;
        }
    }
    let mut loop_owners = vec![usize::MAX; node_count];
    for (index, token) in tokens.iter().enumerate() {
        if matches!(token, Token::DoubleStarSlash) {
            loop_owners[loop_nodes[index]] = index;
        }
    }

    let mut active_seen = vec![false; node_count];
    let mut active = Vec::new();
    let mut stack = Vec::new();
    push_closure(0, &tokens, &mut active, &mut active_seen, &mut stack);
    let mut next_active = Vec::new();
    let mut next_seen = vec![false; node_count];
    for ch in text.chars() {
        next_active.clear();
        for &node in &active {
            if node < token_count {
                match tokens[node] {
                    Token::Literal(expected) if expected == ch => push_closure(
                        node + 1,
                        &tokens,
                        &mut next_active,
                        &mut next_seen,
                        &mut stack,
                    ),
                    Token::AnyChar { allow_slash } if allow_slash || ch != '/' => {
                        push_closure(
                            node + 1,
                            &tokens,
                            &mut next_active,
                            &mut next_seen,
                            &mut stack,
                        );
                    }
                    Token::Star { crosses_slash } if crosses_slash || ch != '/' => {
                        push_closure(node, &tokens, &mut next_active, &mut next_seen, &mut stack);
                    }
                    Token::DoubleStar => {
                        push_closure(node, &tokens, &mut next_active, &mut next_seen, &mut stack)
                    }
                    Token::DoubleStarSlash => {
                        if ch == '/' {
                            push_closure(
                                node,
                                &tokens,
                                &mut next_active,
                                &mut next_seen,
                                &mut stack,
                            );
                        } else {
                            push_raw(loop_nodes[node], &mut next_active, &mut next_seen);
                        }
                    }
                    _ => {}
                }
            } else {
                let owner = loop_owners[node];
                if owner == usize::MAX {
                    continue;
                }
                if ch == '/' {
                    push_closure(owner, &tokens, &mut next_active, &mut next_seen, &mut stack);
                } else {
                    push_raw(node, &mut next_active, &mut next_seen);
                }
            }
        }
        for &node in &active {
            active_seen[node] = false;
        }
        std::mem::swap(&mut active, &mut next_active);
        std::mem::swap(&mut active_seen, &mut next_seen);
        if active.is_empty() {
            return false;
        }
    }
    active_seen[token_count]
}

fn push_raw(node: usize, active: &mut Vec<usize>, seen: &mut [bool]) {
    if !seen[node] {
        seen[node] = true;
        active.push(node);
    }
}

fn push_closure(
    start: usize,
    tokens: &[Token],
    active: &mut Vec<usize>,
    seen: &mut [bool],
    stack: &mut Vec<usize>,
) {
    stack.clear();
    stack.push(start);
    while let Some(node) = stack.pop() {
        if seen[node] {
            continue;
        }
        seen[node] = true;
        active.push(node);
        if node < tokens.len()
            && matches!(
                tokens[node],
                Token::Star { .. } | Token::DoubleStar | Token::DoubleStarSlash
            )
        {
            stack.push(node + 1);
        }
    }
}

/// Escape glob metacharacters (`\`, `*`, `?`) and compact alternation
/// brackets (`[`, `]`) so the result matches only the literal input text in
/// either glob mode and survives `expand_command_alts`.
pub fn escape_glob(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::{GlobMode, glob_match};

    #[test]
    fn double_star_slash_aligns_to_segment_boundaries() {
        assert!(!glob_match("**/foo", "barfoo", GlobMode::Path));
        assert!(
            !glob_match("src/**/foo.rs", "src/notfoo.rs", GlobMode::Path),
            "**/ must not start inside a segment"
        );
        assert!(
            !glob_match("src/**/tests/**", "src/notests/file.rs", GlobMode::Path),
            "**/ must not match a suffix of a segment"
        );
        assert!(glob_match("**/foo", "foo", GlobMode::Path));
        assert!(glob_match("**/foo", "a/b/foo", GlobMode::Path));
        assert!(glob_match("src/**/foo.rs", "src/foo.rs", GlobMode::Path));
        assert!(glob_match(
            "src/**/foo.rs",
            "src/a/b/foo.rs",
            GlobMode::Path
        ));
        assert!(glob_match(
            "src/**/tests/**",
            "src/tests/file.rs",
            GlobMode::Path
        ));
        assert!(glob_match(
            "src/**/tests/**",
            "src/a/tests/b/file.rs",
            GlobMode::Path
        ));
    }

    #[test]
    fn long_text_and_patterns_do_not_overflow_the_stack() {
        let text = "a".repeat(200_000);
        assert!(glob_match("*", &text, GlobMode::Command));
        assert!(glob_match("**", &text, GlobMode::Path));
        let pattern = "?".repeat(100_000);
        let text = "a".repeat(100_000);
        assert!(glob_match(&pattern, &text, GlobMode::Path));
        assert!(!glob_match(&pattern, &"a".repeat(99_999), GlobMode::Path));
    }
}
