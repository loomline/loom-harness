use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::json;
use tempfile::tempdir;

struct TestEnv {
    _dir: tempfile::TempDir,
    home: PathBuf,
    config_dir: PathBuf,
    workspace: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let config_dir = home.join(".config").join("loom");
        let workspace = root.join("ws");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        Self {
            _dir: dir,
            home,
            config_dir,
            workspace,
        }
    }

    fn write_user_config(&self, content: &str) {
        fs::create_dir_all(&self.config_dir).unwrap();
        fs::write(self.config_dir.join("config.toml"), content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loom"));
        command
            .arg("ext")
            .args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home)
            .env("LOOM_CONFIG_DIR", &self.config_dir)
            .env_remove("LOOM_MODEL")
            .env_remove("LOOM_PROVIDER")
            .env_remove("LOOM_BASE_URL");
        command.output().unwrap()
    }
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn toml_list(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("\"{item}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

fn write_package_source(dir: &Path, name: &str, version: &str, requires: &[&str], main_lua: &str) {
    let mut manifest = format!("name = \"{name}\"\nversion = \"{version}\"\n");
    if !requires.is_empty() {
        manifest.push_str(&format!("requires = {}\n", toml_list(requires)));
    }
    write_file(&dir.join("manifest.toml"), &manifest);
    write_file(&dir.join("main.lua"), main_lua);
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "expected success, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
    stdout(output)
}

fn assert_exit(output: &Output, code: i32) -> String {
    assert_eq!(
        output.status.code(),
        Some(code),
        "expected exit {code}\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
    stderr(output)
}

#[test]
fn ext_cli_install_list_remove_and_usage_errors() {
    let env = TestEnv::new();
    let source = env.workspace.join("source/clipkg");
    write_package_source(
        &source,
        "clipkg",
        "1.0.0",
        &["tool:register"],
        "loom.register_tool{ name = \"cli_tool\", execute = function() return \"ok\" end }\n",
    );
    let spec = format!("local:{}", source.display());

    let installed = assert_success(&env.run(&["install", &spec]));
    let expected_dir = env.config_dir.join("packages/clipkg/1.0.0");
    assert!(expected_dir.join("manifest.toml").is_file());
    assert!(expected_dir.join("main.lua").is_file());
    assert!(
        installed.contains(&format!(
            "installed clipkg 1.0.0 (user) at {}",
            expected_dir.display()
        )),
        "{installed}"
    );

    let listed = assert_success(&env.run(&["list"]));
    assert!(
        listed.contains(&format!(
            "user clipkg 1.0.0 capabilities=tool:register path={}",
            expected_dir.display()
        )),
        "{listed}"
    );

    let removed = assert_success(&env.run(&["remove", "clipkg"]));
    assert!(removed.contains("removed clipkg (user)"), "{removed}");
    assert!(!env.config_dir.join("packages/clipkg").exists());
    let empty = assert_success(&env.run(&["list"]));
    assert!(empty.contains("no packages installed"), "{empty}");

    // Missing package is a runtime error (exit 1).
    let missing = env.run(&["remove", "missing"]);
    let text = assert_exit(&missing, 1);
    assert!(text.contains("is not installed"), "{text}");

    // Usage errors exit 2 with usage text.
    for args in [
        vec![],
        vec!["bogus"],
        vec!["install"],
        vec!["remove"],
        vec!["search"],
        vec!["list", "extra"],
        vec!["list", "--unknown"],
        vec!["list", "--approve-added-capabilities", "session:write"],
        vec!["install", "pkg", "--approve-added-capabilities"],
        vec!["list", "--workspace", "a", "--workspace", "b"],
        vec!["list", "--connect", "cmd"],
        vec!["list", "--connect=cmd"],
    ] {
        let output = env.run(&args);
        let text = assert_exit(&output, 2);
        assert!(
            text.contains("usage:") || text.contains("USAGE:"),
            "args {args:?} missing usage:\n{text}"
        );
        assert!(stdout(&output).is_empty(), "args {args:?}");
    }

    let repeated = assert_exit(
        &env.run(&["list", "--workspace", "a", "--workspace", "b"]),
        2,
    );
    assert!(
        repeated.contains("multiple --workspace options require the terminal UI"),
        "{repeated}"
    );
    let connect = assert_exit(&env.run(&["list", "--connect", "cmd"]), 2);
    assert!(
        connect.contains("--connect requires the terminal UI"),
        "{connect}"
    );

    let help = assert_success(&env.run(&["--help"]));
    assert!(help.contains("--approve-added-capabilities"), "{help}");
    assert!(help.contains("--project"), "{help}");
    assert!(help.contains("loom ext install"), "{help}");
}

#[cfg(not(feature = "scripting"))]
#[test]
fn ext_cli_install_rejects_scripting_package_without_scripting_feature() {
    let env = TestEnv::new();
    let source = env.workspace.join("source/needs-scripting");
    write_package_source(
        &source,
        "needs-scripting",
        "1.0.0",
        &["feature:scripting"],
        "",
    );
    let output = env.run(&["install", &format!("local:{}", source.display())]);
    let text = assert_exit(&output, 1);
    assert!(
        text.contains("missing requirement: feature:scripting"),
        "{text}"
    );
    assert!(!env.config_dir.join("packages/needs-scripting").exists());
    assert!(!env.config_dir.join("packages.lock").exists());
}

#[test]
fn ext_cli_approve_added_capabilities_rejects_following_flag_as_value() {
    let env = TestEnv::new();
    env.write_user_config("trust_project = true\n");
    let source = env.workspace.join("source/flagpkg");
    write_package_source(&source, "flagpkg", "1.0.0", &["tool:register"], "");
    let spec = format!("local:{}", source.display());

    let output = env.run(&[
        "install",
        &spec,
        "--approve-added-capabilities",
        "--project",
    ]);
    let text = assert_exit(&output, 2);
    assert!(
        text.contains("--approve-added-capabilities requires a comma-separated token list"),
        "{text}"
    );
    assert!(stdout(&output).is_empty());
    assert!(!env.config_dir.join("packages").exists());
    assert!(!env.config_dir.join("packages.lock").exists());
    assert!(!env.workspace.join(".loom/packages").exists());
}

#[test]
fn ext_cli_consent_is_fail_closed_and_requires_exact_approval() {
    let env = TestEnv::new();
    let v1 = env.workspace.join("source/consent-v1");
    write_package_source(&v1, "consent-pkg", "1.0.0", &["tool:register"], "");
    assert_success(&env.run(&["install", &format!("local:{}", v1.display())]));

    let v2_dir = env.workspace.join("source/consent-v2");
    write_package_source(
        &v2_dir,
        "consent-pkg",
        "1.1.0",
        &["tool:register", "session:write"],
        "",
    );
    let v2 = format!("local:{}", v2_dir.display());

    // No approval: fail closed without mutating state.
    let denied = env.run(&["install", &v2]);
    let text = assert_exit(&denied, 1);
    assert!(
        text.contains("new capabilities require consent: session:write"),
        "{text}"
    );
    assert!(
        text.contains("--approve-added-capabilities session:write"),
        "{text}"
    );
    let root = env.config_dir.join("packages/consent-pkg");
    assert!(root.join("1.0.0").is_dir());
    assert!(!root.join("1.1.0").exists());
    let lock = fs::read_to_string(env.config_dir.join("packages.lock")).unwrap();
    assert!(lock.contains("\"1.0.0\""), "{lock}");
    assert!(!lock.contains("session:write"), "{lock}");

    // Partial and extra token lists are rejected without mutation.
    for approvals in ["tool:register", "session:write,bogus:token", ""] {
        let args = if approvals.is_empty() {
            vec!["install", v2.as_str()]
        } else {
            vec![
                "install",
                v2.as_str(),
                "--approve-added-capabilities",
                approvals,
            ]
        };
        let output = env.run(&args);
        let code = output.status.code();
        assert_eq!(code, Some(1), "args {args:?}\n{}", stderr(&output));
        assert!(!root.join("1.1.0").exists(), "args {args:?}");
    }

    // Exact approval succeeds.
    let approved = assert_success(&env.run(&[
        "install",
        &v2,
        "--approve-added-capabilities",
        "session:write",
    ]));
    assert!(
        approved.contains("installed consent-pkg 1.1.0 (user)"),
        "{approved}"
    );
    assert!(root.join("1.1.0").is_dir());
    assert!(
        root.join("1.0.0").is_dir(),
        "previous generation is retained for rollback"
    );
    let lock = fs::read_to_string(env.config_dir.join("packages.lock")).unwrap();
    assert!(lock.contains("\"1.1.0\""), "{lock}");
    assert!(lock.contains("session:write"), "{lock}");

    // Updating the locked local source to a version that adds a capability
    // also requires exact approval.
    write_package_source(
        &v2_dir,
        "consent-pkg",
        "1.2.0",
        &["tool:register", "session:write", "command:register"],
        "",
    );
    let denied = env.run(&["update", "consent-pkg"]);
    let text = assert_exit(&denied, 1);
    assert!(
        text.contains("new capabilities require consent: command:register"),
        "{text}"
    );
    assert!(root.join("1.1.0").is_dir());
    assert!(!root.join("1.2.0").exists());

    let updated = assert_success(&env.run(&[
        "update",
        "consent-pkg",
        "--approve-added-capabilities=command:register",
    ]));
    assert!(
        updated.contains("updated consent-pkg 1.2.0 (user)"),
        "{updated}"
    );
    assert!(root.join("1.2.0").is_dir());
    assert!(
        root.join("1.1.0").is_dir(),
        "previous generation is retained for rollback"
    );
}

#[test]
fn ext_cli_search_update_and_project_trust_gating() {
    let env = TestEnv::new();
    let v1 = env.workspace.join("source/reg-v1");
    write_package_source(&v1, "regpkg", "1.0.0", &["tool:register"], "");
    let v2 = env.workspace.join("source/reg-v2");
    write_package_source(&v2, "regpkg", "1.1.0", &["tool:register"], "");
    let index_path = env.workspace.join("index.json");
    let index = json!({
        "packages": [{
            "name": "regpkg",
            "description": "Registry package",
            "versions": [
                {"version": "1.0.0", "source": format!("local:{}", v1.display()), "description": "first"},
                {"version": "1.1.0", "source": format!("local:{}", v2.display())}
            ]
        }]
    });
    write_file(&index_path, &index.to_string());
    let registry_line = format!(
        "[packages]\nregistry = \"file://{}\"\n",
        index_path.display()
    );
    env.write_user_config(&registry_line);

    // Project-scope operations require trust_project before touching the
    // registry or filesystem.
    for args in [
        vec!["list", "--project"],
        vec!["search", "regpkg", "--project"],
        vec!["install", &format!("local:{}", v1.display()), "--project"],
        vec!["remove", "regpkg", "--project"],
        vec!["update", "--project"],
    ] {
        let output = env.run(&args);
        let text = assert_exit(&output, 1);
        assert!(text.contains("trusted project"), "args {args:?}:\n{text}");
    }
    assert!(!env.workspace.join(".loom/packages").exists());

    env.write_user_config(&format!("trust_project = true\n{registry_line}"));

    let found = assert_success(&env.run(&["search", "regpkg", "--project"]));
    assert!(
        found.contains("regpkg (1.0.0, 1.1.0) - Registry package"),
        "{found}"
    );
    let none = assert_success(&env.run(&["search", "nomatch", "--project"]));
    assert!(none.contains("no packages match `nomatch`"), "{none}");

    let installed = assert_success(&env.run(&["install", "regpkg@1.0.0", "--project"]));
    let project_dir = env.workspace.join(".loom/packages/regpkg/1.0.0");
    assert!(project_dir.join("manifest.toml").is_file());
    assert!(
        installed.contains(&format!(
            "installed regpkg 1.0.0 (project) at {}",
            project_dir.display()
        )),
        "{installed}"
    );

    let listed = assert_success(&env.run(&["list", "--project"]));
    assert!(
        listed.contains(&format!(
            "project regpkg 1.0.0 capabilities=tool:register path={}",
            project_dir.display()
        )),
        "{listed}"
    );
    // Without --project, the trusted project packages are included after user
    // packages.
    let listed_all = assert_success(&env.run(&["list"]));
    assert!(
        listed_all.contains(&format!(
            "project regpkg 1.0.0 capabilities=tool:register path={}",
            project_dir.display()
        )),
        "{listed_all}"
    );

    let updated = assert_success(&env.run(&["update", "--project"]));
    assert!(
        updated.contains(&format!(
            "updated regpkg 1.1.0 (project) at {}",
            env.workspace.join(".loom/packages/regpkg/1.1.0").display()
        )),
        "{updated}"
    );
    assert!(
        env.workspace.join(".loom/packages/regpkg/1.0.0").is_dir(),
        "previous generation is retained for rollback"
    );

    let removed = assert_success(&env.run(&["remove", "regpkg", "--project"]));
    assert!(removed.contains("removed regpkg (project)"), "{removed}");
    let empty = assert_success(&env.run(&["list", "--project"]));
    assert!(empty.contains("no packages installed"), "{empty}");

    // Empty update reports nothing to update.
    let nothing = assert_success(&env.run(&["update", "--project"]));
    assert!(nothing.contains("nothing to update"), "{nothing}");
}

#[test]
fn ext_cli_approve_added_capabilities_equals_form_rejects_flag_like_value() {
    let env = TestEnv::new();
    env.write_user_config("trust_project = true\n");
    let source = env.workspace.join("source/flagequalspkg");
    write_package_source(&source, "flagequalspkg", "1.0.0", &["tool:register"], "");
    let spec = format!("local:{}", source.display());

    let output = env.run(&["install", &spec, "--approve-added-capabilities=--project"]);
    let text = assert_exit(&output, 2);
    assert!(
        text.contains("--approve-added-capabilities requires a comma-separated token list"),
        "{text}"
    );
    assert!(!env.config_dir.join("packages").exists());
    assert!(!env.workspace.join(".loom/packages").exists());
}

fn write_static_package(dir: &Path, transform: impl FnOnce(String) -> String) {
    let manifest = r#"name = "demo-pkg"
version = "0.1.0"
description = "Static package"
entry = "main.lua"
requires = ["tool:register"]
skills = ["skills/guide/SKILL.md"]
prompts = ["prompts/review.md"]
themes = ["themes/dark.json"]
subagents = ["agents/reviewer.json"]
resource_filters = ["!skills/private*"]
config_schema = "config.schema.json"
depends_on = ["base-pkg"]

[metadata]
homepage = "https://example.test/demo"
repository = "https://example.test/repo"
license = "MIT"
changelog = "CHANGELOG.md"

[host_compat]
min_host_version = "0.1.0"
max_host_version = "1.0.0"
max_api_version = "1"
"#
    .to_string();
    write_file(&dir.join("manifest.toml"), &transform(manifest));
    write_file(
        &dir.join("main.lua"),
        "error(\"static validation must never execute package code\")\n",
    );
    write_file(
        &dir.join("skills/guide/SKILL.md"),
        "---\nname: guide\ndescription: Guide\n---\nGuide body.\n",
    );
    write_file(
        &dir.join("prompts/review.md"),
        "---\ndescription: Review\n---\nReview $1.\n",
    );
    write_file(&dir.join("themes/dark.json"), "{\"name\":\"dark\"}\n");
    write_file(
        &dir.join("agents/reviewer.json"),
        "{\"name\":\"reviewer\",\"description\":\"Review code\",\"prompt\":\"Review carefully.\"}\n",
    );
    write_file(
        &dir.join("config.schema.json"),
        "{\"type\":\"object\",\"properties\":{\"enabled_flag\":{\"type\":\"boolean\"}},\"additionalProperties\":false}\n",
    );
}

#[test]
fn ext_cli_create_test_and_inspect_validate_statically() {
    let env = TestEnv::new();
    let dest = env.workspace.join("scaffold/demo-pkg");
    let dest_arg = dest.display().to_string();

    let created = assert_success(&env.run(&["create", "demo-pkg", "--dir", &dest_arg]));
    assert!(
        created.contains(&format!("created demo-pkg at {}", dest.display())),
        "{created}"
    );
    let scaffold_manifest = fs::read_to_string(dest.join("manifest.toml")).unwrap();
    assert!(
        scaffold_manifest.contains("name = \"demo-pkg\""),
        "{scaffold_manifest}"
    );
    assert!(
        scaffold_manifest.contains("config_schema = \"config.schema.json\""),
        "{scaffold_manifest}"
    );
    assert!(dest.join("main.lua").is_file());
    assert!(dest.join("config.schema.json").is_file());

    let duplicate = env.run(&["create", "demo-pkg", "--dir", &dest_arg]);
    let duplicate_text = assert_exit(&duplicate, 1);
    assert!(
        duplicate_text.contains("already exists"),
        "{duplicate_text}"
    );

    write_static_package(&dest, |manifest| manifest);
    let tested = assert_success(&env.run(&["test", &dest_arg]));
    assert!(tested.contains("valid package demo-pkg 0.1.0"), "{tested}");
    for expected in [
        "package: demo-pkg 0.1.0",
        "capabilities: tool:register",
        "skills: skills/guide/SKILL.md",
        "prompts: prompts/review.md",
        "themes: themes/dark.json",
        "subagents: agents/reviewer.json",
        "resource_filters: !skills/private*",
        "metadata: homepage=https://example.test/demo repository=https://example.test/repo license=MIT changelog=CHANGELOG.md",
        "host_compat: min=0.1.0 max=1.0.0 max_api=1",
        "depends_on: base-pkg",
        "config_schema: config.schema.json",
        "digest: ",
        "source: none",
        "provenance: none",
    ] {
        assert!(tested.contains(expected), "missing {expected:?}:\n{tested}");
    }
    assert!(
        !tested.contains("linked:"),
        "path inspection has no lock state: {tested}"
    );

    let inspected = assert_success(&env.run(&["inspect", &dest_arg]));
    assert_eq!(
        inspected.trim_end(),
        expected_inspect_body(&tested).trim_end(),
        "inspect and test agree"
    );

    // Invalid Lua syntax fails statically without executing anything when the
    // Lua runtime validator is compiled in.
    #[cfg(feature = "scripting")]
    {
        write_file(&dest.join("main.lua"), "function broken(\n");
        let bad_lua = assert_exit(&env.run(&["test", &dest_arg]), 1);
        assert!(bad_lua.contains("invalid Lua syntax"), "{bad_lua}");
        let bad_inspect = assert_exit(&env.run(&["inspect", &dest_arg]), 1);
        assert!(bad_inspect.contains("invalid Lua syntax"), "{bad_inspect}");
        let bad_install = assert_exit(
            &env.run(&["install", &format!("local:{}", dest.display())]),
            1,
        );
        assert!(bad_install.contains("invalid Lua syntax"), "{bad_install}");
        assert!(!env.config_dir.join("packages/demo-pkg").exists());
    }

    // Invalid JSON config schema.
    write_static_package(&dest, |manifest| manifest);
    write_file(&dest.join("config.schema.json"), "{ not json");
    let bad_json = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(
        bad_json.contains("config schema") && bad_json.contains("not valid JSON"),
        "{bad_json}"
    );

    // Schema that compiles as JSON but is not an object schema.
    write_file(&dest.join("config.schema.json"), "{\"type\":\"string\"}");
    let bad_schema = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(
        bad_schema.contains("config schema") && bad_schema.contains("invalid"),
        "{bad_schema}"
    );
    write_file(
        &dest.join("config.schema.json"),
        "{\"type\":\"object\",\"properties\":{},\"additionalProperties\":false}\n",
    );

    // Missing declared skill path.
    write_static_package(&dest, |manifest| {
        manifest.replace(
            "skills = [\"skills/guide/SKILL.md\"]",
            "skills = [\"skills/missing.md\"]",
        )
    });
    let missing_skill = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(
        missing_skill.contains("skills/missing.md") && missing_skill.contains("not found"),
        "{missing_skill}"
    );

    // Subagent definition must parse as a JSON/TOML table without executing.
    write_static_package(&dest, |manifest| manifest);
    write_file(&dest.join("agents/reviewer.json"), "[]\n");
    let bad_subagent = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(
        bad_subagent.contains("must be a JSON object"),
        "{bad_subagent}"
    );
    write_file(
        &dest.join("agents/reviewer.json"),
        "{\"name\":\"reviewer\",\"description\":\"Review code\"}\n",
    );

    // Entry checksum mismatch.
    write_static_package(&dest, |manifest| {
        format!("sha256 = \"{}\"\n{manifest}", "0".repeat(64))
    });
    let bad_sha = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(bad_sha.contains("sha256 mismatch"), "{bad_sha}");

    // Resource filters use the loom-resources filter grammar.
    write_static_package(&dest, |manifest| {
        manifest.replace(
            "resource_filters = [\"!skills/private*\"]",
            "resource_filters = [\"bad-rule\"]",
        )
    });
    let bad_filter = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(
        bad_filter.contains("resource_filters") && bad_filter.contains("must start with"),
        "{bad_filter}"
    );

    // Host compatibility outside the host bounds fails closed at parse.
    write_static_package(&dest, |manifest| {
        manifest
            .replace(
                "min_host_version = \"0.1.0\"",
                "min_host_version = \"0.0.0\"",
            )
            .replace(
                "max_host_version = \"1.0.0\"",
                "max_host_version = \"0.0.1\"",
            )
    });
    let bad_host = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(
        bad_host.contains("requires host version <= 0.0.1"),
        "{bad_host}"
    );

    write_static_package(&dest, |manifest| {
        manifest
            .replace(
                "min_host_version = \"0.1.0\"",
                "min_host_version = \"99.0.0\"",
            )
            .replace(
                "max_host_version = \"1.0.0\"",
                "max_host_version = \"100.0.0\"",
            )
    });
    let too_old = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(
        too_old.contains("requires host version >= 99.0.0"),
        "{too_old}"
    );

    write_static_package(&dest, |manifest| {
        manifest.replace("max_api_version = \"1\"", "max_api_version = \"0\"")
    });
    let bad_api = assert_exit(&env.run(&["test", &dest_arg]), 1);
    assert!(bad_api.contains("supports extension API <= 0"), "{bad_api}");

    // Symlinks anywhere in the tree are rejected.
    #[cfg(unix)]
    {
        write_static_package(&dest, |manifest| manifest);
        let outside = env.workspace.join("outside.txt");
        write_file(&outside, "secret");
        std::os::unix::fs::symlink(&outside, dest.join("extra-link.txt")).unwrap();
        let symlinked = assert_exit(&env.run(&["test", &dest_arg]), 1);
        assert!(
            symlinked.contains("symbolic link") || symlinked.contains("symlink"),
            "{symlinked}"
        );
    }
}

fn expected_inspect_body(test_output: &str) -> String {
    test_output.lines().skip(1).collect::<Vec<_>>().join("\n")
}

#[test]
fn ext_cli_link_unlink_and_rollback_workflow() {
    let env = TestEnv::new();
    let source = env.workspace.join("source/devpkg");
    write_package_source(&source, "devpkg", "1.0.0", &[], "-- devpkg\n");
    let source_arg = source.display().to_string();
    let canonical = source.canonicalize().unwrap();

    // Linking requires explicit developer mode and never mutates state on denial.
    let no_dev = env.run(&["link", &source_arg]);
    let no_dev_text = assert_exit(&no_dev, 1);
    assert!(no_dev_text.contains("developer mode"), "{no_dev_text}");
    assert!(!env.config_dir.join("packages.lock").exists());
    assert!(!env.workspace.join(".loom").exists());

    // Project scope linking requires project trust even in developer mode.
    let untrusted = env.run(&["link", &source_arg, "--developer-mode", "--project"]);
    let untrusted_text = assert_exit(&untrusted, 1);
    assert!(
        untrusted_text.contains("trusted project"),
        "{untrusted_text}"
    );
    assert!(!env.workspace.join(".loom").exists());

    let linked = assert_success(&env.run(&["link", &source_arg, "--developer-mode", "--user"]));
    assert!(
        linked.contains(&format!(
            "linked devpkg 1.0.0 (user) from {}",
            canonical.display()
        )),
        "{linked}"
    );
    let listed = assert_success(&env.run(&["list"]));
    assert!(
        listed.contains(&format!(
            "user devpkg 1.0.0 capabilities=none path={}",
            canonical.display()
        )),
        "{listed}"
    );

    let inspected = assert_success(&env.run(&["inspect", "devpkg"]));
    for expected in [
        "package: devpkg 1.0.0",
        "linked: true",
        &format!("source: local:{}", canonical.display()),
        "provenance: none",
        "digest: ",
    ] {
        assert!(
            inspected.contains(expected),
            "missing {expected:?}:\n{inspected}"
        );
    }

    // Static path inspection has no linked/source lock metadata.
    let by_path = assert_success(&env.run(&["inspect", &source_arg]));
    assert!(by_path.contains("package: devpkg 1.0.0"), "{by_path}");
    assert!(by_path.contains("source: none"), "{by_path}");
    assert!(!by_path.contains("linked:"), "{by_path}");

    // Linked packages cannot be rolled back; unlink is the removal path.
    let linked_rollback = env.run(&["rollback", "devpkg"]);
    let linked_rollback_text = assert_exit(&linked_rollback, 1);
    assert!(
        linked_rollback_text.contains("cannot be rolled back"),
        "{linked_rollback_text}"
    );

    let unlinked = assert_success(&env.run(&["unlink", "devpkg", "--user"]));
    assert!(unlinked.contains("unlinked devpkg (user)"), "{unlinked}");
    assert!(source.join("manifest.toml").is_file());
    assert!(assert_success(&env.run(&["list"])).contains("no packages installed"));
    let unlink_again = env.run(&["unlink", "devpkg"]);
    let unlink_again_text = assert_exit(&unlink_again, 1);
    assert!(
        unlink_again_text.contains("is not linked"),
        "{unlink_again_text}"
    );

    // Install, update, and toggle rollback between retained generations.
    let roll_source = env.workspace.join("source/rollpkg");
    write_package_source(&roll_source, "rollpkg", "1.0.0", &[], "-- v1\n");
    let installed =
        assert_success(&env.run(&["install", &format!("local:{}", roll_source.display())]));
    assert!(
        installed.contains("installed rollpkg 1.0.0 (user)"),
        "{installed}"
    );
    write_package_source(&roll_source, "rollpkg", "1.1.0", &[], "-- v2\n");
    let updated = assert_success(&env.run(&["update", "rollpkg"]));
    assert!(
        updated.contains("updated rollpkg 1.1.0 (user)"),
        "{updated}"
    );

    let rolled = assert_success(&env.run(&["rollback", "rollpkg"]));
    let v1_dir = env.config_dir.join("packages/rollpkg/1.0.0");
    assert!(
        rolled.contains(&format!(
            "rolled back rollpkg to 1.0.0 (user) at {}",
            v1_dir.display()
        )),
        "{rolled}"
    );
    let lock = fs::read_to_string(env.config_dir.join("packages.lock")).unwrap();
    assert!(lock.contains("\"1.0.0\""), "{lock}");

    let toggled = assert_success(&env.run(&["rollback", "rollpkg"]));
    let v2_dir = env.config_dir.join("packages/rollpkg/1.1.0");
    assert!(
        toggled.contains(&format!(
            "rolled back rollpkg to 1.1.0 (user) at {}",
            v2_dir.display()
        )),
        "{toggled}"
    );
    assert!(
        fs::read_to_string(env.config_dir.join("packages.lock"))
            .unwrap()
            .contains("\"1.1.0\"")
    );

    let missing = env.run(&["rollback", "unknown-pkg"]);
    let missing_text = assert_exit(&missing, 1);
    assert!(missing_text.contains("is not installed"), "{missing_text}");

    let fresh_source = env.workspace.join("source/freshpkg");
    write_package_source(&fresh_source, "freshpkg", "1.0.0", &[], "-- fresh\n");
    assert_success(&env.run(&["install", &format!("local:{}", fresh_source.display())]));
    let no_previous = env.run(&["rollback", "freshpkg"]);
    let no_previous_text = assert_exit(&no_previous, 1);
    assert!(
        no_previous_text.contains("no previous generation"),
        "{no_previous_text}"
    );
}
