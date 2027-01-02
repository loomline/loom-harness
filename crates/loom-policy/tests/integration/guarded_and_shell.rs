use std::path::Path;

use loom_core::{
    ApprovalMode, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest,
    ToolAnnotations,
};
use loom_policy::{
    PermissionRule, PolicyEngine, ReadOnlyShellPolicy, RuleSource, ScopedRuleRejectReason,
    intersect_decisions, simulate_allow_rules, suggest_prefix_rules_checked,
    suggest_prefix_rules_or_exact,
};
use serde_json::json;

fn shell_req(mode: &str, tool: &str, command: &str, workdir: Option<&str>) -> PermissionRequest {
    let mut args = json!({ "cmd": command });
    if let Some(wd) = workdir {
        args.as_object_mut()
            .unwrap()
            .insert("cwd".to_string(), json!(wd));
    }
    let mut annotations = ToolAnnotations::default().with_shell_command_arg("cmd");
    if workdir.is_some() {
        annotations = annotations.with_workdir_arg("cwd");
    }
    PermissionRequest::new("c1", tool, args, PermissionMode::new(mode), false)
        .with_annotations(annotations)
}

fn edit_req(mode: &str, path: &str) -> PermissionRequest {
    let annotations = ToolAnnotations::default()
        .with_file_edit_hint(true)
        .with_path_arg("file");
    PermissionRequest::new(
        "c1",
        "write_custom",
        json!({ "file": path }),
        PermissionMode::new(mode),
        false,
    )
    .with_annotations(annotations)
}

#[test]
fn guarded_mode_precedence_and_user_once_enforcement() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("ok.txt"), "hi").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("target.txt"), ws.join("link.txt")).unwrap();

    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::GUARDED),
        vec![
            PermissionRule::new("run_cmd", PermissionDecision::deny("no force push"))
                .with_command("git push --force *")
                .with_source(RuleSource::User),
            PermissionRule::new("run_cmd", PermissionDecision::ask("manual review"))
                .with_command("cargo publish *")
                .with_source(RuleSource::User),
            PermissionRule::new("run_cmd", PermissionDecision::allow())
                .with_command("rm -rf /")
                .with_source(RuleSource::User),
        ],
    )
    .with_workspace_root(&ws);

    // Explicit Deny wins unconditionally in guarded mode.
    assert!(matches!(
        engine.evaluate(&shell_req(
            PermissionMode::GUARDED,
            "run_cmd",
            "git push --force origin main",
            None
        )),
        PermissionDecision::Deny { .. }
    ));

    // Dangerous command escalates to UserOnce even if an Allow rule matches.
    let danger = engine.evaluate(&shell_req(
        PermissionMode::GUARDED,
        "run_cmd",
        "rm -rf /",
        None,
    ));
    assert_eq!(danger.approval_mode(), Some(ApprovalMode::UserOnce));

    // Explicit Ask rule stays Ask (Standard).
    let explicit_ask = engine.evaluate(&shell_req(
        PermissionMode::GUARDED,
        "run_cmd",
        "cargo publish --dry-run",
        None,
    ));
    assert_eq!(explicit_ask.approval_mode(), Some(ApprovalMode::Standard));

    // In-workspace normal command and edit are allowed.
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::GUARDED,
            "run_cmd",
            "cargo test -p loom-policy",
            None
        )),
        PermissionDecision::Allow
    );
    assert_eq!(
        engine.evaluate(&edit_req(PermissionMode::GUARDED, "src/lib.rs")),
        PermissionDecision::Allow
    );

    // Protected path escalates to UserOnce.
    let protected = engine.evaluate(&edit_req(PermissionMode::GUARDED, ".git/config"));
    assert_eq!(protected.approval_mode(), Some(ApprovalMode::UserOnce));

    // Outside-workspace path and workdir escalate to UserOnce.
    let outside_path = engine.evaluate(&edit_req(
        PermissionMode::GUARDED,
        outside.join("x.rs").to_str().unwrap(),
    ));
    assert_eq!(outside_path.approval_mode(), Some(ApprovalMode::UserOnce));
    let outside_wd = engine.evaluate(&shell_req(
        PermissionMode::GUARDED,
        "run_cmd",
        "ls",
        Some(outside.to_str().unwrap()),
    ));
    assert_eq!(outside_wd.approval_mode(), Some(ApprovalMode::UserOnce));

    #[cfg(unix)]
    {
        let symlink = engine.evaluate(&edit_req(PermissionMode::GUARDED, "link.txt"));
        assert_eq!(symlink.approval_mode(), Some(ApprovalMode::UserOnce));
    }

    // default and accept-edits also force UserOnce on dangerous commands.
    for mode in [PermissionMode::DEFAULT, PermissionMode::ACCEPT_EDITS] {
        let decision = PolicyEngine::new(PermissionMode::new(mode)).evaluate(&shell_req(
            mode,
            "run_cmd",
            "sudo rm -rf /tmp/foo",
            None,
        ));
        assert_eq!(decision.approval_mode(), Some(ApprovalMode::UserOnce));
    }
}

#[test]
fn readonly_shell_classifier_is_opt_in_and_annotation_driven() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("sub")).unwrap();

    // Disabled by default in PolicyEngine::new().
    let default_engine =
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_workspace_root(&ws);
    assert!(matches!(
        default_engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "runner",
            "git status",
            None
        )),
        PermissionDecision::Ask { .. }
    ));

    // Enabled via with_readonly_shell_classifier; works on arbitrary tool name.
    let engine = default_engine.with_readonly_shell_classifier(ReadOnlyShellPolicy::default());
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "custom_exec",
            "git status",
            None
        )),
        PermissionDecision::Allow
    );

    // Tool without shell_command_arg annotation is never auto-allowed even if named "bash".
    let unannotated = PermissionRequest::new(
        "c1",
        "bash",
        json!({ "command": "git status" }),
        PermissionMode::new(PermissionMode::DEFAULT),
        false,
    );
    assert!(matches!(
        engine.evaluate(&unannotated),
        PermissionDecision::Ask { .. }
    ));

    // dont-ask does NOT auto-allow read-only shell commands.
    let dont_ask = PolicyEngine::new(PermissionMode::new(PermissionMode::DONT_ASK))
        .with_workspace_root(&ws)
        .with_readonly_shell_classifier(ReadOnlyShellPolicy::default());
    assert!(matches!(
        dont_ask.evaluate(&shell_req(
            PermissionMode::DONT_ASK,
            "custom_exec",
            "git status",
            None
        )),
        PermissionDecision::Deny { .. }
    ));
}

#[test]
fn readonly_shell_classifier_accepts_safe_and_rejects_adversarial_commands() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("sub")).unwrap();
    let policy = ReadOnlyShellPolicy::default();

    for safe in [
        "git status",
        "git diff HEAD -- src/lib.rs",
        "git log -n 5",
        "git show HEAD:Cargo.toml",
        "git branch",
        "git branch -a",
        "git branch --show-current",
        "git branch --list 'feat/*'",
        "git rev-parse HEAD",
        "git ls-files",
        "git ls-tree HEAD",
        "git describe --tags",
        "git tag -l 'v*'",
        "git remote -v",
        "git blame src/lib.rs",
        "git --version",
        "git -C sub status",
        "ls -la",
        "pwd",
        "cat Cargo.toml",
        "head -n 20 Cargo.toml",
        "tail -n 20 Cargo.toml",
        "wc -l Cargo.toml",
        "rg foo src/",
        "grep -n bar Cargo.toml",
        "find . -name '*.rs' -type f -maxdepth 3",
        "sed -n '1,20p' Cargo.toml",
        "jq '.a' data.json",
        "env",
        "echo 'literal $HOME'",
        "cargo check",
        "cargo metadata --no-deps",
        "cargo tree",
        "rustc --version",
        "ls && git status",
        "ls || true",
        "ls || :",
        "echo hi 2>&1",
        "echo hi >/dev/null",
        "echo hi 2>/dev/null",
        "RUST_LOG=debug cargo check",
        "PAGER=cat git log -n 5",
        "GIT_PAGER=cat git diff",
        "time cargo check",
        "timeout 30 cargo check",
        "cd sub && ls -la",
    ] {
        assert!(
            policy.is_read_only(safe, Some(&ws)),
            "expected read-only command to be accepted: {safe}"
        );
    }

    let too_long = "ls ".to_string() + &"a".repeat(10_005);
    for unsafe_cmd in [
        "echo hi > f",
        "echo hi >> f",
        "echo hi >| f",
        "echo hi &>/dev/null",
        "cat $(id)",
        "echo \"$(id)\"",
        "echo `id`",
        "cat <(ls)",
        "echo $HOME",
        "echo ${HOME}",
        "echo $((1+1))",
        "echo {a,b}",
        "(ls)",
        "{ ls; }",
        "ls &",
        "if true; then ls; fi",
        "find . -exec rm {} +",
        "find . -execdir sh {} ;",
        "find . -ok rm {} ;",
        "find . -delete",
        "find . -fls out",
        "find . -fprint out",
        "find . -name *.rs",
        "sed -i s/a/b/ f",
        "sed -n '1e id' f",
        "sed -n '1w out' f",
        "sed '1p' f",
        "git -c core.hooksPath=/tmp status",
        "git -C /tmp status",
        "git -C ../outside status",
        "git branch new-branch",
        "git branch -d old",
        "git branch -D main",
        "git tag v1.0",
        "git remote add origin https://example.com/r.git",
        "git diff --output=/tmp/patch",
        "cd /tmp && git status",
        "cd sub && git status",
        "pushd sub && ls",
        "bash -c ls",
        "sh -c id",
        "python3 -c 'print(1)'",
        "node -e '1'",
        "awk '{print $1}' f",
        "curl https://example.com",
        "wget https://example.com",
        "xargs ls",
        "rg --pre=sh foo",
        "sort -o out.txt f",
        "uniq a.txt b.txt",
        "tree -o out.txt",
        "printf -v out hi",
        "env FOO=1 ls",
        "LD_PRELOAD=/tmp/x.so ls",
        "PATH=/tmp ls",
        "RUSTFLAGS=-Awarnings cargo check",
        "GIT_CONFIG_COUNT=1 git status",
        "PAGER=sh git log",
        "cargo check --config net.offline=true",
        "ls\nrm -rf /",
        "ls\r\nfoo",
        "ls \x1b[31mfoo",
        too_long.as_str(),
    ] {
        assert!(
            !policy.is_read_only(unsafe_cmd, Some(&ws)),
            "expected adversarial command to be rejected: {unsafe_cmd}"
        );
    }

    // Build checks can be disabled independently.
    let no_build = ReadOnlyShellPolicy::default().without_build_checks();
    assert!(!no_build.is_read_only("cargo check", Some(&ws)));
    assert!(no_build.is_read_only("git status", Some(&ws)));
}

#[test]
fn prefix_rule_derivation_trailing_star_alts_incremental_and_simulation() {
    let ws = Path::new("/ws");
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("run", PermissionDecision::allow())
                .with_command("cargo [fmt --check|clippy] *"),
            PermissionRule::new("run", PermissionDecision::deny("no publish"))
                .with_command("cargo publish *"),
        ],
    )
    .with_workspace_root(ws)
    .with_readonly_shell_classifier(ReadOnlyShellPolicy::default());

    // Trailing ` *` matches 0 args and extra args, never prefix-glued tokens.
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run",
            "cargo clippy",
            None
        )),
        PermissionDecision::Allow
    );
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run",
            "cargo clippy --all-targets",
            None
        )),
        PermissionDecision::Allow
    );
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run",
            "cargo fmt --check",
            None
        )),
        PermissionDecision::Allow
    );
    assert!(matches!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run",
            "cargo clippyfoo",
            None
        )),
        PermissionDecision::Ask { .. }
    ));

    // Subcommand-aware prefix depth.
    let test_sug = suggest_prefix_rules_checked(
        &shell_req(
            PermissionMode::DEFAULT,
            "run",
            "cargo test -p loom-policy",
            None,
        ),
        &engine,
        &[],
    )
    .unwrap();
    assert!(test_sug.is_prefix);
    assert_eq!(test_sug.rules.len(), 1);
    assert_eq!(test_sug.rules[0].command.as_deref(), Some("cargo test *"));

    let npm_sug = suggest_prefix_rules_checked(
        &shell_req(
            PermissionMode::DEFAULT,
            "run",
            "npm run build -- --watch",
            None,
        ),
        &engine,
        &[],
    )
    .unwrap();
    assert_eq!(npm_sug.rules[0].command.as_deref(), Some("npm run build *"));

    let simple_sug = suggest_prefix_rules_checked(
        &shell_req(PermissionMode::DEFAULT, "run", "mkdir -p target/tmp", None),
        &engine,
        &[],
    )
    .unwrap();
    assert_eq!(simple_sug.rules[0].command.as_deref(), Some("mkdir *"));

    // Incremental compound suggestion skips read-only AND already-allowed segments.
    let compound_sug = suggest_prefix_rules_checked(
        &shell_req(
            PermissionMode::DEFAULT,
            "run",
            "git status && cargo fmt --check && cargo test -p loom-core",
            None,
        ),
        &engine,
        &[],
    )
    .unwrap();
    assert_eq!(compound_sug.rules.len(), 1);
    assert_eq!(
        compound_sug.rules[0].command.as_deref(),
        Some("cargo test *")
    );

    // Mixed read-only + allowed compound command evaluates to Allow after adding prefix.
    let mut with_test = engine.clone();
    with_test = with_test.with_rule(compound_sug.rules[0].clone());
    assert_eq!(
        with_test.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run",
            "git status && cargo test -p loom-policy",
            None
        )),
        PermissionDecision::Allow
    );

    // Banned root refuses prefixing; or_exact falls back for non-banned? No, bash is banned in exact too.
    assert!(matches!(
        suggest_prefix_rules_checked(
            &shell_req(PermissionMode::DEFAULT, "run", "bash -c ls", None),
            &engine,
            &[]
        ),
        Err(ScopedRuleRejectReason::BannedLauncher(_))
    ));
    assert!(matches!(
        suggest_prefix_rules_checked(
            &shell_req(PermissionMode::DEFAULT, "run", "rm -rf target/tmp", None),
            &engine,
            &[]
        ),
        Err(ScopedRuleRejectReason::BannedLauncher(_))
    ));
    // rm is not in BANNED_LAUNCHER_PREFIXES, so or_exact can provide an exact single command.
    let rm_exact = suggest_prefix_rules_or_exact(
        &shell_req(PermissionMode::DEFAULT, "run", "rm -rf target/tmp", None),
        &engine,
        &[],
    )
    .unwrap();
    assert!(!rm_exact.is_prefix);
    assert_eq!(
        rm_exact.rules[0].command.as_deref(),
        Some("rm -rf target/tmp")
    );

    // Control-char spoofing rejected even on or_exact.
    assert_eq!(
        suggest_prefix_rules_or_exact(
            &shell_req(PermissionMode::DEFAULT, "run", "cargo test\nrm -rf /", None),
            &engine,
            &[]
        ),
        Err(ScopedRuleRejectReason::ControlChars)
    );
    assert_eq!(
        suggest_prefix_rules_or_exact(
            &shell_req(PermissionMode::DEFAULT, "run", "cargo test \x1b[2K", None),
            &engine,
            &[]
        ),
        Err(ScopedRuleRejectReason::ControlChars)
    );

    // Simulation catches a conflicting Deny rule and suppresses misleading Allow rule.
    let publish_req = shell_req(
        PermissionMode::DEFAULT,
        "run",
        "cargo publish --dry-run",
        None,
    );
    let candidate = vec![
        PermissionRule::new("run", PermissionDecision::allow()).with_command("cargo publish *"),
    ];
    assert!(!simulate_allow_rules(&engine, &candidate, &publish_req));

    // Unsafe env var rejected.
    assert!(matches!(
        suggest_prefix_rules_checked(
            &shell_req(
                PermissionMode::DEFAULT,
                "run",
                "LD_PRELOAD=/tmp/x.so cargo test",
                None
            ),
            &engine,
            &[]
        ),
        Err(ScopedRuleRejectReason::UnsafeEnvVar(_))
    ));

    // Safe diagnostic env var stripped before deriving prefix.
    let env_sug = suggest_prefix_rules_checked(
        &shell_req(
            PermissionMode::DEFAULT,
            "run",
            "RUST_BACKTRACE=1 cargo test -p loom-core",
            None,
        ),
        &engine,
        &[],
    )
    .unwrap();
    assert_eq!(env_sug.rules[0].command.as_deref(), Some("cargo test *"));
}

#[test]
fn intersect_decisions_preserves_user_once() {
    let combined = intersect_decisions(
        PermissionDecision::ask("parent"),
        PermissionDecision::ask_user_once("child danger"),
    );
    assert_eq!(combined.approval_mode(), Some(ApprovalMode::UserOnce));
}

#[test]
fn extra_safe_env_vars_thread_through_rule_matching_and_simulation() {
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![PermissionRule::new("run", PermissionDecision::allow()).with_command("cargo test *")],
    )
    .with_readonly_shell_classifier(
        ReadOnlyShellPolicy::default().with_extra_safe_env_vars(["MY_DIAG_FLAG"]),
    );

    let req = shell_req(
        PermissionMode::DEFAULT,
        "run",
        "MY_DIAG_FLAG=1 cargo test -p loom-core",
        None,
    );
    assert_eq!(engine.evaluate(&req), PermissionDecision::Allow);

    let req_other = shell_req(
        PermissionMode::DEFAULT,
        "run",
        "MY_DIAG_FLAG=1 cargo publish --dry-run",
        None,
    );
    let cand = vec![
        PermissionRule::new("run", PermissionDecision::allow()).with_command("cargo publish *"),
    ];
    assert!(simulate_allow_rules(&engine, &cand, &req_other));

    // Non-whitelisted env var still fails closed.
    let unsafe_req = shell_req(
        PermissionMode::DEFAULT,
        "run",
        "EVIL_FLAG=1 cargo test -p loom-core",
        None,
    );
    assert!(matches!(
        engine.evaluate(&unsafe_req),
        PermissionDecision::Ask { .. }
    ));
}

#[test]
fn compound_allow_with_readonly_shell_rejects_redirects_and_globs() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("run_cmd", PermissionDecision::allow())
                .with_command("cargo test *"),
        ],
    )
    .with_workspace_root(&ws)
    .with_readonly_shell_classifier(ReadOnlyShellPolicy::default());

    for cmd in [
        "cargo test && echo pwn > .git/hooks/pre-commit",
        "cargo test && cat /etc/passwd > out.txt",
        "cargo test && find . -name *",
    ] {
        assert!(
            matches!(
                engine.evaluate(&shell_req(PermissionMode::DEFAULT, "run_cmd", cmd, None)),
                PermissionDecision::Ask { .. }
            ),
            "compound command must not be auto-allowed: {cmd}"
        );
    }

    // Genuine read-only companion segment remains allowed.
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run_cmd",
            "cargo test && git status",
            None
        )),
        PermissionDecision::Allow
    );
}

#[test]
fn readonly_shell_and_wrapper_stripping_reject_late_flags_prefixes_and_time_output() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let policy = ReadOnlyShellPolicy::default();

    for unsafe_cmd in [
        "sed -n 1p -i foo.txt",
        "sed -n 1p foo.txt -e '1e id'",
        "git grep -Osh foo",
        "git grep -nOsh foo",
        "git grep --open-files-in-pager=sh foo",
        "git grep --op=sh foo",
        "git grep --open=sh foo",
        "git diff-tree --output=/tmp/patch HEAD",
        "git diff-tree --ext-diff HEAD",
        "git diff-index --output=/tmp/patch HEAD",
        "git diff-index -O/tmp/order HEAD",
        "git diff-files --output=/tmp/patch",
        "git diff-files --ext-diff",
        "git diff-files -O/tmp/order",
        "sort --out=/tmp/x f",
        "sort --out /tmp/x f",
        "sort --compress=sh f",
        "sort --compress-prog=sh f",
    ] {
        assert!(
            !policy.is_read_only(unsafe_cmd, Some(&ws)),
            "expected command to be rejected as non-readonly: {unsafe_cmd}"
        );
    }

    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("run_cmd", PermissionDecision::allow())
                .with_command("cargo test *"),
        ],
    )
    .with_workspace_root(&ws);
    for wrapped in [
        "time -o .git/hooks/pre-commit cargo test",
        "time --output=.git/hooks/pre-commit cargo test",
        "time --output .git/hooks/pre-commit cargo test",
        "time -o/tmp/out cargo test",
        "time -ao.git/hooks/pre-commit cargo test",
        "time --out=.git/hooks/pre-commit cargo test",
    ] {
        assert!(
            matches!(
                engine.evaluate(&shell_req(
                    PermissionMode::DEFAULT,
                    "run_cmd",
                    wrapped,
                    None
                )),
                PermissionDecision::Ask { .. }
            ),
            "time -o/--output wrapper must not be stripped for Allow rule: {wrapped}"
        );
    }
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run_cmd",
            "time -p cargo test -p loom-policy",
            None
        )),
        PermissionDecision::Allow
    );
}

#[test]
fn readonly_shell_rejects_git_external_filter_flags_and_escaped_brackets_match_literally() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let policy = ReadOnlyShellPolicy::default();
    for unsafe_cmd in [
        "git cat-file --filters HEAD:Cargo.toml",
        "git cat-file --textconv HEAD:Cargo.toml",
        "git cat-file --filters=HEAD:Cargo.toml",
        "git show --textconv HEAD",
        "git diff --textconv HEAD",
        "git log --textconv -n 1",
    ] {
        assert!(
            !policy.is_read_only(unsafe_cmd, Some(&ws)),
            "external filter/textconv flag must not be read-only: {unsafe_cmd}"
        );
    }
    assert!(policy.is_read_only("git cat-file -p HEAD:Cargo.toml", Some(&ws)));

    // Bracketed command text stays literal when escaped for generated rules.
    let literal = "chmod [a]";
    let deny = PermissionRule::new("run", PermissionDecision::deny("bracket deny"))
        .with_command(loom_policy::escape_glob(literal));
    let allow = PermissionRule::new("run", PermissionDecision::allow())
        .with_command(loom_policy::escape_glob(literal));
    let deny_engine =
        PolicyEngine::with_rules(PermissionMode::new(PermissionMode::DEFAULT), vec![deny]);
    assert!(matches!(
        deny_engine.evaluate(&shell_req(PermissionMode::DEFAULT, "run", literal, None)),
        PermissionDecision::Deny { .. }
    ));
    assert!(matches!(
        deny_engine.evaluate(&shell_req(PermissionMode::DEFAULT, "run", "chmod a", None)),
        PermissionDecision::Ask { .. }
    ));
    let allow_engine =
        PolicyEngine::with_rules(PermissionMode::new(PermissionMode::DEFAULT), vec![allow]);
    assert_eq!(
        allow_engine.evaluate(&shell_req(PermissionMode::DEFAULT, "run", literal, None)),
        PermissionDecision::Allow
    );
    assert!(matches!(
        allow_engine.evaluate(&shell_req(PermissionMode::DEFAULT, "run", "chmod a", None)),
        PermissionDecision::Ask { .. }
    ));
}

#[test]
fn guarded_dangerous_heuristic_flags_destructive_git_operations() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let engine =
        PolicyEngine::new(PermissionMode::new(PermissionMode::GUARDED)).with_workspace_root(&ws);
    for command in [
        "git push --force origin main",
        "git push -f origin main",
        "git push --force-with-lease origin main",
        "git reset --hard HEAD~1",
        "git clean -fdx",
        "git -C sub push --force",
    ] {
        let decision = engine.evaluate(&shell_req(
            PermissionMode::GUARDED,
            "run_cmd",
            command,
            None,
        ));
        assert_eq!(
            decision.approval_mode(),
            Some(ApprovalMode::UserOnce),
            "expected UserOnce for destructive git command `{command}`: {decision:?}"
        );
    }
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::GUARDED,
            "run_cmd",
            "git push origin main",
            None
        )),
        PermissionDecision::Allow
    );
}

#[test]
fn restrictive_command_rules_strip_arbitrary_leading_env_assignments() {
    let engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::DEFAULT),
        vec![
            PermissionRule::new("run_cmd", PermissionDecision::deny("no push"))
                .with_command("git push *"),
            PermissionRule::new("run_cmd", PermissionDecision::ask("ask deploy"))
                .with_command("deploy-cli *"),
            PermissionRule::new("run_cmd", PermissionDecision::allow())
                .with_command("cargo test *"),
        ],
    )
    .with_readonly_shell_classifier(
        ReadOnlyShellPolicy::default().with_extra_safe_env_vars(["CUSTOM_DIAG"]),
    );

    // Deny rule must match regardless of leading arbitrary env vars or safe wrappers.
    for cmd in [
        "FOO=1 git push origin main",
        "GIT_SSH_COMMAND=evil git push",
        "FOO=1 BAR=2 time -p git push origin main",
        "CUSTOM_DIAG=1 git push origin main",
        "echo ok && FOO=1 git push origin main",
    ] {
        assert!(
            matches!(
                engine.evaluate(&shell_req(PermissionMode::DEFAULT, "run_cmd", cmd, None)),
                PermissionDecision::Deny { .. }
            ),
            "Deny rule must match `{cmd}`"
        );
    }

    // Ask rule must match through arbitrary leading env vars even when otherwise allowed.
    let ask_engine = PolicyEngine::with_rules(
        PermissionMode::new(PermissionMode::GUARDED),
        vec![
            PermissionRule::new("run_cmd", PermissionDecision::ask("ask deploy"))
                .with_command("deploy-cli *"),
        ],
    );
    for cmd in ["FOO=1 deploy-cli prod", "GIT_SSH_COMMAND=evil deploy-cli"] {
        assert!(
            matches!(
                ask_engine.evaluate(&shell_req(PermissionMode::GUARDED, "run_cmd", cmd, None)),
                PermissionDecision::Ask { .. }
            ),
            "Ask rule must match `{cmd}`"
        );
    }

    // Allow rule must remain strict: custom extra safe env var matches, arbitrary env does not.
    assert_eq!(
        engine.evaluate(&shell_req(
            PermissionMode::DEFAULT,
            "run_cmd",
            "CUSTOM_DIAG=1 cargo test -p loom-policy",
            None
        )),
        PermissionDecision::Allow
    );
    for cmd in [
        "FOO=1 cargo test -p loom-policy",
        "GIT_SSH_COMMAND=evil cargo test",
    ] {
        assert!(
            matches!(
                engine.evaluate(&shell_req(PermissionMode::DEFAULT, "run_cmd", cmd, None)),
                PermissionDecision::Ask { .. }
            ),
            "Allow rule must NOT match arbitrary env prefix `{cmd}`"
        );
    }
}

#[test]
fn readonly_shell_strict_allowlists_for_tree_sort_git_tag_and_date() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let policy = ReadOnlyShellPolicy::default();

    for safe in [
        "tree -a -L 2",
        "tree -- -ao",
        "sort -rn -k2,2 file.txt",
        "sort -t: -k 1,1 file.txt",
        "sort --numeric-sort --reverse --unique file.txt",
        "sort --key=2,2 --field-separator=, file.txt",
        "sort -",
        "git tag",
        "git tag -l \"v*\"",
        "git tag -l --sort=-creatordate --format='%(refname:short)'",
        "git tag --verify v1.0",
        "git tag -n5 -l",
        "date",
        "date -u +%Y-%m-%d",
        "date -Iseconds",
        "date -R",
        "date -d yesterday +%F",
        "date -r 0 +%F",
        "date -j -f '%Y-%m-%d' '2027-01-01' '+%s'",
        "date -- '+%Y-%m-%d'",
    ] {
        assert!(
            policy.is_read_only(safe, Some(&ws)),
            "expected safe read-only command to be accepted: {safe}"
        );
    }

    for unsafe_cmd in [
        "tree -ao /tmp/out",
        "tree -fo /tmp/out",
        "tree -aio /tmp/out",
        "tree --output=/tmp/out",
        "tree --output /tmp/out",
        "sort --o=/tmp/x",
        "sort --ou=/tmp/x",
        "sort --com=sh",
        "sort --compr=sh",
        "sort -ro /tmp/x",
        "sort --files0-from=list.txt",
        "sort file.txt --o=/tmp/x",
        "sort -T /tmp file.txt",
        "sort -k",
        "git tag -l -df v1",
        "git tag -l -am msg v1",
        "git tag -l --message=msg v1",
        "git tag -l --unknown",
        "git tag -- v1",
        "git tag -l --sort",
        "date -s '2027-01-01'",
        "date --set='2027-01-01'",
        "date --set=2027-01-01",
        "date 01020304",
        "date -f '%Y' '2027'",
        "date -- 01020304",
        "date -us",
    ] {
        assert!(
            !policy.is_read_only(unsafe_cmd, Some(&ws)),
            "expected unsafe command to be rejected: {unsafe_cmd}"
        );
    }
}

#[test]
fn policy_engine_enforces_path_arg_on_read_only_search_tools() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let engine =
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_workspace_root(&ws);
    let annotations = ToolAnnotations {
        read_only_hint: true,
        ..ToolAnnotations::default()
    }
    .with_path_arg("path");

    let inside_req = PermissionRequest::new(
        "c1",
        "glob",
        json!({ "path": "src", "pattern": "*.rs" }),
        PermissionMode::new(PermissionMode::DEFAULT),
        true,
    )
    .with_annotations(annotations.clone());
    assert_eq!(engine.evaluate(&inside_req), PermissionDecision::Allow);

    let outside_req = PermissionRequest::new(
        "c2",
        "glob",
        json!({ "path": outside.to_str().unwrap(), "pattern": "*.rs" }),
        PermissionMode::new(PermissionMode::DEFAULT),
        true,
    )
    .with_annotations(annotations);
    assert!(matches!(
        engine.evaluate(&outside_req),
        PermissionDecision::Ask { .. }
    ));
}
