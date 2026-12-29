use loom_core::{PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest};
use loom_policy::{PermissionRule, PolicyEngine, escape_glob};
use serde_json::json;

fn request(
    mode: &str,
    tool: &str,
    arguments: serde_json::Value,
    is_read_only: bool,
) -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        tool,
        arguments,
        PermissionMode::new(mode),
        is_read_only,
    )
}

#[test]
fn command_glob_star_crosses_slashes_and_question_matches_one_char() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("cargo *"))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("ls ?"));

    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "cargo build --manifest-path a/b/Cargo.toml" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "cargo build /tmp/x" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls a" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls ab" }),
            false
        )),
        PermissionDecision::ask("tool `bash` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "npm test" }),
            false
        )),
        PermissionDecision::ask("tool `bash` requires approval")
    );
}

#[test]
fn path_glob_star_stays_in_segment_and_double_star_crosses_segments() {
    let single = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("src/*.rs"));
    assert_eq!(
        single.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/a.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        single.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/nested/a.rs" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        single.evaluate(&request(
            "default",
            "write",
            json!({ "path": "other.rs" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );

    let trailing_double = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("src/**"));
    assert_eq!(
        trailing_double.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/a.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        trailing_double.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/a/b/c.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        trailing_double.evaluate(&request(
            "default",
            "write",
            json!({ "path": "other/a.rs" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );

    let lockfiles = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("write", PermissionDecision::deny("no lockfiles"))
            .with_path("**/*.lock"),
    );
    assert_eq!(
        lockfiles.evaluate(&request(
            "default",
            "write",
            json!({ "path": "Cargo.lock" }),
            false
        )),
        PermissionDecision::deny("no lockfiles")
    );
    assert_eq!(
        lockfiles.evaluate(&request(
            "default",
            "write",
            json!({ "path": "a/b/foo.lock" }),
            false
        )),
        PermissionDecision::deny("no lockfiles")
    );
    assert_eq!(
        lockfiles.evaluate(&request(
            "default",
            "write",
            json!({ "path": "Cargo.toml" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
}

#[test]
fn path_double_star_slash_requires_segment_boundaries() {
    let allow_foo = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("**/foo"));
    assert_eq!(
        allow_foo.evaluate(&request(
            "default",
            "write",
            json!({ "path": "nested/foo" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        allow_foo.evaluate(&request(
            "default",
            "write",
            json!({ "path": "barfoo" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );

    let allow_foo_rs = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("write", PermissionDecision::allow()).with_path("src/**/foo.rs"),
    );
    assert_eq!(
        allow_foo_rs.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/foo.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        allow_foo_rs.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/a/b/foo.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        allow_foo_rs.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/notfoo.rs" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );

    let deny_tests = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("write", PermissionDecision::deny("no test writes"))
            .with_path("src/**/tests/**"),
    );
    assert_eq!(
        deny_tests.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/tests/a.rs" }),
            false
        )),
        PermissionDecision::deny("no test writes")
    );
    assert_eq!(
        deny_tests.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/notests/file.rs" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
}

#[test]
fn path_glob_question_mark_does_not_cross_slash() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("a?b"))
        .with_rule(PermissionRule::new("edit", PermissionDecision::allow()).with_path("src/?.rs"));
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "axb" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "a/b" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "edit",
            json!({ "path": "src/a.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "edit",
            json!({ "path": "src/ab.rs" }),
            false
        )),
        PermissionDecision::ask("tool `edit` requires approval")
    );
}

#[test]
fn path_leading_dot_slash_is_normalized_before_matching() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("src/*.rs"));
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "./src/a.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    // Only a leading `./` is stripped; other path text stays intact.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "./other/a.rs" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
}

#[test]
fn path_rules_normalize_leading_dot_slash_on_both_sides() {
    for literal in ["./src/a.rs", "./src/*.rs", "./foo"] {
        let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
            PermissionRule::new("write", PermissionDecision::allow())
                .with_path(escape_glob(literal)),
        );
        let stripped = literal.strip_prefix("./").unwrap();
        for path in [literal, stripped] {
            assert_eq!(
                engine.evaluate(&request("default", "write", json!({ "path": path }), false)),
                PermissionDecision::allow(),
                "escaped literal {literal:?} must match request {path:?}"
            );
        }
    }

    let handwritten = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("./foo"));
    for path in ["./foo", "foo"] {
        assert_eq!(
            handwritten.evaluate(&request("default", "write", json!({ "path": path }), false)),
            PermissionDecision::allow(),
            "hand-written ./foo must match request {path:?}"
        );
    }
    assert_eq!(
        handwritten.evaluate(&request(
            "default",
            "write",
            json!({ "path": "./bar" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
}

#[test]
fn missing_or_non_string_command_and_path_do_not_match() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("**"))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("*"));

    assert_eq!(
        engine.evaluate(&request("default", "write", json!({}), false)),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request("default", "write", json!({ "path": 42 }), false)),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request("default", "write", json!({ "path": null }), false)),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request("default", "bash", json!({ "path": "x" }), false)),
        PermissionDecision::ask("tool `bash` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request("default", "bash", json!({ "command": 7 }), false)),
        PermissionDecision::ask("tool `bash` requires approval")
    );
}

#[test]
fn rule_can_combine_tool_and_path() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("write", PermissionDecision::allow()).with_path("src/**"));
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/a.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
    // Same path but a different tool does not match the `write` rule.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "edit",
            json!({ "path": "src/a.rs" }),
            false
        )),
        PermissionDecision::ask("tool `edit` requires approval")
    );
    // Same tool but outside the path does not match.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "docs/a.md" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
}

#[test]
fn all_specified_matchers_must_match() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("write", PermissionDecision::allow())
            .with_path("src/**")
            .with_argument_contains("\"mode\":\"ro\""),
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/a.rs", "mode": "ro" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "src/a.rs", "mode": "rw" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "write",
            json!({ "path": "docs/a.md", "mode": "ro" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );

    let bash = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("bash", PermissionDecision::allow())
            .with_command("echo *")
            .with_argument_contains("\"safe\":true"),
    );
    assert_eq!(
        bash.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "echo hi", "safe": true }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        bash.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "echo hi", "safe": false }),
            false
        )),
        PermissionDecision::ask("tool `bash` requires approval")
    );
    assert_eq!(
        bash.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "cat hi", "safe": true }),
            false
        )),
        PermissionDecision::ask("tool `bash` requires approval")
    );
}

#[test]
fn first_matching_rule_wins_with_glob_matchers() {
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("bash", PermissionDecision::deny("no direct git"))
                .with_command("git *"),
            PermissionRule::new("bash", PermissionDecision::allow()).with_command("*"),
        ],
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "git status" }),
            false
        )),
        PermissionDecision::deny("no direct git")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "cargo test" }),
            false
        )),
        PermissionDecision::allow()
    );

    let reversed = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("bash", PermissionDecision::allow()).with_command("*"),
            PermissionRule::new("bash", PermissionDecision::deny("no direct git"))
                .with_command("git *"),
        ],
    );
    // With deny > ask > allow precedence, a later deny still beats an earlier
    // broad allow.
    assert_eq!(
        reversed.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "git status" }),
            false
        )),
        PermissionDecision::deny("no direct git")
    );
}

#[test]
fn explicit_deny_rules_still_win_in_bypass_mode() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::BYPASS))
        .with_rule(
            PermissionRule::new("bash", PermissionDecision::deny("no shell writes"))
                .with_command("rm *"),
        )
        .with_rule(
            PermissionRule::new("write", PermissionDecision::deny("no secrets"))
                .with_path("secrets/**"),
        );
    assert_eq!(
        engine.evaluate(&request(
            "bypass",
            "bash",
            json!({ "command": "rm -rf build" }),
            false
        )),
        PermissionDecision::deny("no shell writes")
    );
    assert_eq!(
        engine.evaluate(&request(
            "bypass",
            "bash",
            json!({ "command": "ls" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "bypass",
            "write",
            json!({ "path": "secrets/key.txt" }),
            false
        )),
        PermissionDecision::deny("no secrets")
    );
    assert_eq!(
        engine.evaluate(&request(
            "bypass",
            "write",
            json!({ "path": "src/a.rs" }),
            false
        )),
        PermissionDecision::allow()
    );
}

#[test]
fn dangerous_command_escalation_is_unchanged_with_glob_rules() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("ls *"));
    // A matching allow rule must not wave through the dangerous heuristic.
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls -la && rm -rf /" }),
            false
        )),
        PermissionDecision::ask_user_once("dangerous command: recursive removal of root or home")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls -la" }),
            false
        )),
        PermissionDecision::allow()
    );

    let deny = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("bash", PermissionDecision::deny("blocked")).with_command("rm *"),
    );
    assert_eq!(
        deny.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "rm -rf /" }),
            false
        )),
        PermissionDecision::deny("blocked")
    );

    let dont_ask = PolicyEngine::new(PermissionMode::new(PermissionMode::DONT_ASK))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("ls *"));
    assert_eq!(
        dont_ask.evaluate(&request(
            "dont-ask",
            "bash",
            json!({ "command": "ls -la && rm -rf /" }),
            false
        )),
        PermissionDecision::deny("dangerous command: recursive removal of root or home")
    );
}

#[test]
fn dangerous_commands_with_attached_operators_still_ask() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("bash", PermissionDecision::allow()).with_command("*"));
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "ls;sudo id" }),
            false
        )),
        PermissionDecision::ask_user_once("dangerous command: privilege escalation via sudo")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "rm -rf /&&echo hi" }),
            false
        )),
        PermissionDecision::ask_user_once("dangerous command: recursive removal of root or home")
    );
}

#[test]
fn wildcard_tool_rule_matches_unknown_tools() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT))
        .with_rule(PermissionRule::new("*", PermissionDecision::allow()).with_path("docs/**"))
        .with_rule(
            PermissionRule::new("*", PermissionDecision::deny("no network")).with_command("curl *"),
        );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "mystery_tool",
            json!({ "path": "docs/guide.md" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "mystery_tool",
            json!({ "path": "src/secret.rs" }),
            false
        )),
        PermissionDecision::ask("tool `mystery_tool` requires approval")
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "custom_shell",
            json!({ "command": "curl https://example.com" }),
            false
        )),
        PermissionDecision::deny("no network")
    );
}

#[test]
fn escaped_literal_command_matches_only_the_exact_text() {
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_command(escape_glob("git log --format=*?\\")),
        ],
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "git log --format=*?\\" }),
            false
        )),
        PermissionDecision::allow()
    );
    for other in [
        "git log --format=anything",
        "git log --format=*a",
        "git log --format=*?x",
        "git log --format=??\\",
        "git log --format=*?",
    ] {
        assert_eq!(
            engine.evaluate(&request(
                "default",
                "bash",
                json!({ "command": other }),
                false
            )),
            PermissionDecision::ask("tool `bash` requires approval"),
            "{other}"
        );
    }
}

#[test]
fn escape_glob_round_trips_metacharacters_and_backslashes() {
    for literal in [
        "plain command",
        "echo *",
        "what?",
        "a\\b",
        "\\*\\?\\\\",
        "backslash at end\\",
        "path/with/*/literal?.txt",
    ] {
        let pattern = escape_glob(literal);
        let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
            PermissionRule::new("bash", PermissionDecision::allow()).with_command(&pattern),
        );
        assert_eq!(
            engine.evaluate(&request(
                "default",
                "bash",
                json!({ "command": literal }),
                false
            )),
            PermissionDecision::allow(),
            "{literal:?} escaped as {pattern:?}"
        );
        if literal.is_ascii() && !literal.is_empty() {
            let mut mutated = literal.replace('*', "x");
            mutated = mutated.replace('?', "y");
            mutated = mutated.replace('\\', "z");
            if mutated != literal {
                assert_eq!(
                    engine.evaluate(&request(
                        "default",
                        "bash",
                        json!({ "command": mutated }),
                        false
                    )),
                    PermissionDecision::ask("tool `bash` requires approval"),
                    "{literal:?} escaped as {pattern:?} must not match {mutated:?}"
                );
            }
        }
    }
}

#[test]
fn trailing_lone_backslash_matches_a_literal_backslash() {
    let engine = PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
        PermissionRule::new("bash", PermissionDecision::allow()).with_command("echo \\"),
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "echo \\" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        engine.evaluate(&request(
            "default",
            "bash",
            json!({ "command": "echo " }),
            false
        )),
        PermissionDecision::ask("tool `bash` requires approval")
    );
}

#[test]
fn path_mode_supports_escaped_metacharacters_and_backslashes() {
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("write", PermissionDecision::allow())
                .with_path(escape_glob("src/*.rs")),
            PermissionRule::new("write", PermissionDecision::allow())
                .with_path(escape_glob("docs/what?.md")),
            PermissionRule::new("write", PermissionDecision::allow()).with_path("notes\\*.txt"),
        ],
    );
    for allowed in ["src/*.rs", "docs/what?.md", "notes*.txt"] {
        assert_eq!(
            engine.evaluate(&request(
                "default",
                "write",
                json!({ "path": allowed }),
                false
            )),
            PermissionDecision::allow(),
            "{allowed}"
        );
    }
    for denied in [
        "src/a.rs",
        "src/nested/*.rs",
        "docs/whatever.md",
        "docs/what.md",
        "notes-a.txt",
    ] {
        assert_eq!(
            engine.evaluate(&request(
                "default",
                "write",
                json!({ "path": denied }),
                false
            )),
            PermissionDecision::ask("tool `write` requires approval"),
            "{denied}"
        );
    }

    let backslash = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("write", PermissionDecision::allow())
                .with_path(escape_glob("dir\\file.txt")),
            PermissionRule::new("write", PermissionDecision::allow()).with_path("tail/"),
        ],
    );
    assert_eq!(
        backslash.evaluate(&request(
            "default",
            "write",
            json!({ "path": "dir\\file.txt" }),
            false
        )),
        PermissionDecision::allow()
    );
    assert_eq!(
        backslash.evaluate(&request(
            "default",
            "write",
            json!({ "path": "dir/file.txt" }),
            false
        )),
        PermissionDecision::ask("tool `write` requires approval")
    );
}

#[test]
fn new_fields_are_optional_in_serde_round_trips() {
    let plain: PermissionRule =
        serde_json::from_value(json!({ "tool": "bash", "decision": { "type": "allow" } })).unwrap();
    assert!(plain.command.is_none());
    assert!(plain.path.is_none());
    let value = serde_json::to_value(&plain).unwrap();
    assert!(value.get("command").is_none());
    assert!(value.get("path").is_none());

    let rule = PermissionRule::new("bash", PermissionDecision::allow())
        .with_command("git *")
        .with_path("src/**");
    let value = serde_json::to_value(&rule).unwrap();
    assert_eq!(value["command"], json!("git *"));
    assert_eq!(value["path"], json!("src/**"));
    let round_trip: PermissionRule = serde_json::from_value(value).unwrap();
    assert_eq!(round_trip, rule);
}
