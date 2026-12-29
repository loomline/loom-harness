use std::process::Command;

use loom_coding_agent::headless::OutputFormat;
use loom_coding_agent::repl::{CliArgs, parse_cli_args, usage};

fn parse(list: &[&str]) -> Result<CliArgs, String> {
    let args: Vec<String> = list.iter().map(|value| value.to_string()).collect();
    parse_cli_args(&args)
}

fn assert_usage_error(error: &str, needles: &[&str]) {
    assert!(
        error.contains("usage"),
        "usage error must include usage line: {error}"
    );
    for needle in needles {
        assert!(error.contains(needle), "error missing `{needle}`: {error}");
    }
}

#[test]
fn print_flag_forms_and_defaults() {
    let default = parse(&[]).unwrap();
    assert!(default.print.is_none());
    assert_eq!(default.output_format, OutputFormat::Text);
    assert!(default.model.is_none());
    assert!(default.permission_mode.is_none());
    assert!(default.ui_mode.is_none());
    assert!(default.session.is_none());
    assert!(!default.help);
    assert!(!default.version);

    for args in [
        vec!["-p", "hello"],
        vec!["--print", "hello"],
        vec!["--print=hello"],
    ] {
        let parsed = parse(&args).unwrap();
        assert_eq!(parsed.print.as_deref(), Some("hello"), "{args:?}");
        assert_eq!(parsed.output_format, OutputFormat::Text, "{args:?}");
    }

    let spaced = parse(&["--print", "say hello"]).unwrap();
    assert_eq!(spaced.print.as_deref(), Some("say hello"));
    let spaced_eq = parse(&["--print=say hello"]).unwrap();
    assert_eq!(spaced_eq.print.as_deref(), Some("say hello"));
}

#[test]
fn output_format_forms() {
    let json = parse(&["--print", "hi", "--output-format", "json"]).unwrap();
    assert_eq!(json.output_format, OutputFormat::Json);
    let json_eq = parse(&["--output-format=json", "--print=hi"]).unwrap();
    assert_eq!(json_eq.output_format, OutputFormat::Json);
    let text = parse(&["--print", "hi", "--output-format=text"]).unwrap();
    assert_eq!(text.output_format, OutputFormat::Text);
    let explicit_text = parse(&["-p", "hi", "--output-format", "text"]).unwrap();
    assert_eq!(explicit_text.output_format, OutputFormat::Text);

    assert!(OutputFormat::parse("text").is_ok());
    assert!(OutputFormat::parse("json").is_ok());
    let error = OutputFormat::parse("yaml").unwrap_err();
    assert!(error.contains("yaml") && error.contains("text") && error.contains("json"));
}

#[test]
fn output_format_usage_errors() {
    let unknown = parse(&["--print", "hi", "--output-format", "yaml"]).unwrap_err();
    assert_usage_error(&unknown, &["output format", "yaml"]);
    let unknown_eq = parse(&["--print", "hi", "--output-format=YAML"]).unwrap_err();
    assert_usage_error(&unknown_eq, &["output format", "YAML"]);
    let missing = parse(&["--print", "hi", "--output-format"]).unwrap_err();
    assert_usage_error(&missing, &["--output-format"]);
    let empty = parse(&["--print", "hi", "--output-format="]).unwrap_err();
    assert_usage_error(&empty, &["--output-format"]);
    let leading_dash = parse(&["--print", "hi", "--output-format", "-json"]).unwrap_err();
    assert_usage_error(&leading_dash, &["--output-format"]);
    let without_print = parse(&["--output-format", "json"]).unwrap_err();
    assert_usage_error(&without_print, &["--output-format", "--print"]);
    let without_print_eq = parse(&["--output-format=text"]).unwrap_err();
    assert_usage_error(&without_print_eq, &["--output-format", "--print"]);
}

#[test]
fn print_usage_errors() {
    let missing = parse(&["--print"]).unwrap_err();
    assert_usage_error(&missing, &["--print"]);
    let missing_short = parse(&["-p"]).unwrap_err();
    assert_usage_error(&missing_short, &["--print"]);
    let empty = parse(&["--print="]).unwrap_err();
    assert_usage_error(&empty, &["--print"]);
    let leading_dash = parse(&["--print", "-x"]).unwrap_err();
    assert_usage_error(&leading_dash, &["--print"]);
    let leading_dash_eq = parse(&["--print=-x"]).unwrap_err();
    assert_usage_error(&leading_dash_eq, &["--print"]);
}

#[test]
fn model_and_permission_mode_forms() {
    let model = parse(&["--print", "hi", "--model", "claude-sonnet-4-5"]).unwrap();
    assert_eq!(model.model.as_deref(), Some("claude-sonnet-4-5"));
    let model_eq = parse(&["--model=claude-haiku-4-5", "--print=hi"]).unwrap();
    assert_eq!(model_eq.model.as_deref(), Some("claude-haiku-4-5"));
    let repl_model = parse(&["--model", "claude-sonnet-4-5"]).unwrap();
    assert_eq!(repl_model.model.as_deref(), Some("claude-sonnet-4-5"));

    for mode in ["default", "accept-edits", "guarded", "dont-ask", "bypass"] {
        let parsed = parse(&["--print", "hi", "--permission-mode", mode]).unwrap();
        assert_eq!(parsed.permission_mode.as_deref(), Some(mode));
        let parsed_eq = parse(&[&format!("--permission-mode={mode}"), "--print=hi"]).unwrap();
        assert_eq!(parsed_eq.permission_mode.as_deref(), Some(mode));
    }
    let repl_mode = parse(&["--permission-mode", "bypass"]).unwrap();
    assert_eq!(repl_mode.permission_mode.as_deref(), Some("bypass"));
    let resume_mode = parse(&["--resume", "abc", "--permission-mode=default"]).unwrap();
    assert_eq!(resume_mode.permission_mode.as_deref(), Some("default"));
}

#[test]
fn model_and_permission_mode_usage_errors() {
    let missing_model = parse(&["--model"]).unwrap_err();
    assert_usage_error(&missing_model, &["--model"]);
    let empty_model = parse(&["--model="]).unwrap_err();
    assert_usage_error(&empty_model, &["--model"]);
    let dash_model = parse(&["--model", "-x"]).unwrap_err();
    assert_usage_error(&dash_model, &["--model"]);

    let invalid_mode = parse(&["--print", "hi", "--permission-mode", "bogus"]).unwrap_err();
    assert_usage_error(&invalid_mode, &["permission mode", "bogus"]);
    let invalid_mode_eq = parse(&["--permission-mode=bogus", "--print=hi"]).unwrap_err();
    assert_usage_error(&invalid_mode_eq, &["permission mode", "bogus"]);
    let missing_mode = parse(&["--permission-mode"]).unwrap_err();
    assert_usage_error(&missing_mode, &["--permission-mode"]);
    let empty_mode = parse(&["--permission-mode="]).unwrap_err();
    assert_usage_error(&empty_mode, &["--permission-mode"]);

    let model_with_server = parse(&["--app-server", "--model", "claude-sonnet-4-5"]).unwrap_err();
    assert_usage_error(&model_with_server, &["--model", "--app-server"]);
    let mode_with_server = parse(&["--permission-mode=bypass", "--app-server"]).unwrap_err();
    assert_usage_error(&mode_with_server, &["--permission-mode", "--app-server"]);
}

#[test]
fn ui_mode_forms_and_usage_errors() {
    for mode in ["fullscreen", "inline", "auto"] {
        let spaced = parse(&["--ui-mode", mode]).unwrap();
        assert_eq!(spaced.ui_mode.as_deref(), Some(mode));
        let equals = parse(&[&format!("--ui-mode={mode}")]).unwrap();
        assert_eq!(equals.ui_mode.as_deref(), Some(mode));
    }
    let normalized = parse(&["--ui-mode", " INLINE "]).unwrap();
    assert_eq!(normalized.ui_mode.as_deref(), Some("inline"));

    let invalid = parse(&["--ui-mode", "split"]).unwrap_err();
    assert_usage_error(&invalid, &["ui mode", "split"]);
    let invalid_eq = parse(&["--ui-mode=split"]).unwrap_err();
    assert_usage_error(&invalid_eq, &["ui mode", "split"]);
    let missing = parse(&["--ui-mode"]).unwrap_err();
    assert_usage_error(&missing, &["--ui-mode"]);
    let empty = parse(&["--ui-mode="]).unwrap_err();
    assert_usage_error(&empty, &["--ui-mode"]);
}

#[test]
fn session_flag_forms_and_usage_errors() {
    let session = parse(&["--print", "hi", "--session", "sess-1"]).unwrap();
    assert_eq!(session.session.as_deref(), Some("sess-1"));
    let session_eq = parse(&["--session=sess-2", "--print=hi"]).unwrap();
    assert_eq!(session_eq.session.as_deref(), Some("sess-2"));

    let without_print = parse(&["--session", "sess-1"]).unwrap_err();
    assert_usage_error(&without_print, &["--session", "--print"]);
    let without_print_eq = parse(&["--session=sess-1"]).unwrap_err();
    assert_usage_error(&without_print_eq, &["--session", "--print"]);
    let missing = parse(&["--print", "hi", "--session"]).unwrap_err();
    assert_usage_error(&missing, &["--session"]);
    let empty = parse(&["--print", "hi", "--session="]).unwrap_err();
    assert_usage_error(&empty, &["--session"]);
}

#[test]
fn print_conflicts_with_app_server_and_resume() {
    let server = parse(&["--print", "hi", "--app-server"]).unwrap_err();
    assert_usage_error(&server, &["--print", "--app-server"]);
    let server_eq = parse(&["--app-server", "--print=hi"]).unwrap_err();
    assert_usage_error(&server_eq, &["--print", "--app-server"]);
    let resume = parse(&["--print", "hi", "--resume", "abc"]).unwrap_err();
    assert_usage_error(&resume, &["--print", "--resume"]);
    let resume_before = parse(&["--resume=abc", "-p", "hi"]).unwrap_err();
    assert_usage_error(&resume_before, &["--print", "--resume"]);
    let existing = parse(&["--resume", "abc", "--app-server"]).unwrap_err();
    assert_usage_error(&existing, &["--resume", "--app-server"]);
}

#[test]
fn usage_documents_headless_mode() {
    let text = usage();
    for needle in [
        "-p, --print <prompt>",
        "--output-format <fmt>",
        "--session <id>",
        "--model <id>",
        "--permission-mode <mode>",
        "--ui-mode <mode>",
        "HEADLESS:",
        "fail closed",
        "approval",
        "denied",
        "--permission-mode bypass",
        "--permission-mode accept-edits",
    ] {
        assert!(text.contains(needle), "usage missing `{needle}`:\n{text}");
    }
}

#[test]
fn binary_help_mentions_headless_flags() {
    let output = Command::new(env!("CARGO_BIN_EXE_loom"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    for needle in ["--print", "--output-format", "HEADLESS"] {
        assert!(
            stdout.contains(needle),
            "help missing `{needle}`:\n{stdout}"
        );
    }
}

#[test]
fn binary_invalid_args_exit_code_2() {
    let output = Command::new(env!("CARGO_BIN_EXE_loom"))
        .arg("--print")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("usage"), "stderr missing usage:\n{stderr}");
}

struct CliEnv {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    workspace: std::path::PathBuf,
}

impl CliEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let config_dir = home.join(".config").join("loom");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        // Project resources load only for a trusted project; configure trust in
        // the user layer so the workspace needs no provider credentials.
        std::fs::write(config_dir.join("config.toml"), "trust_project = true\n").unwrap();
        Self {
            _dir: dir,
            home,
            config_dir,
            workspace,
        }
    }

    fn write_resource(&self, relative: &str, content: &str) {
        let path = self.workspace.join(".loom").join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_loom"))
            .args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home)
            .env("LOOM_CONFIG_DIR", &self.config_dir)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("LOOM_MODEL")
            .env_remove("LOOM_PROVIDER")
            .env_remove("LOOM_BASE_URL")
            .output()
            .unwrap()
    }
}

#[test]
fn binary_headless_display_commands_run_offline_and_submit_commands_require_provider() {
    let env = CliEnv::new();
    env.write_resource(
        "prompts/review.md",
        "---\ndescription: Review\n---\nReview $1 now.\n",
    );
    env.write_resource(
        "skills/guide/SKILL.md",
        "---\nname: guide\ndescription: Guide\n---\nGuide body.\n",
    );

    let ext = env.run(&[
        "-p",
        "/ext list --project",
        "--workspace",
        env.workspace.to_str().unwrap(),
    ]);
    assert!(
        ext.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&ext.stdout),
        String::from_utf8_lossy(&ext.stderr)
    );
    assert_eq!(
        String::from_utf8(ext.stdout).unwrap(),
        "no packages installed\n"
    );

    let json = env.run(&["--print", "/ext list --project", "--output-format", "json"]);
    assert!(
        json.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&json.stdout),
        String::from_utf8_lossy(&json.stderr)
    );
    let stdout = String::from_utf8(json.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let value: serde_json::Value = serde_json::from_str(stdout.trim_end()).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "type": "command_result",
            "name": "ext",
            "output": "no packages installed"
        })
    );

    // SubmitToModel commands (templates and skills) must initialize the real
    // provider rather than returning raw expanded text without credentials.
    for prompt in ["/review src", "/guide"] {
        let output = env.run(&["-p", prompt]);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{prompt}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty(), "{prompt}");
    }

    let unknown = env.run(&["-p", "/missing"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(unknown.stdout.is_empty());
    let stderr = String::from_utf8(unknown.stderr).unwrap();
    assert!(stderr.contains("unknown command: missing"), "{stderr}");
}

#[cfg(feature = "scripting")]
#[test]
fn binary_headless_slash_command_runs_lua_extension_command() {
    let env = CliEnv::new();
    env.write_resource(
        "extensions/cmd.lua",
        r#"
loom.register_command{
  name = "hello",
  execute = function(args, ctx) return "hi " .. args end,
}
"#,
    );

    let text = env.run(&["-p", "/hello ada"]);
    assert!(
        text.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&text.stdout),
        String::from_utf8_lossy(&text.stderr)
    );
    assert_eq!(String::from_utf8(text.stdout).unwrap(), "hi ada\n");

    let json = env.run(&["-p", "/hello bob", "--output-format=json"]);
    assert!(
        json.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&json.stdout),
        String::from_utf8_lossy(&json.stderr)
    );
    let stdout = String::from_utf8(json.stdout).unwrap();
    let value: serde_json::Value = serde_json::from_str(stdout.trim_end()).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"type": "command_result", "name": "hello", "output": "hi bob"})
    );
}

#[test]
fn binary_headless_display_commands_ignore_invalid_model_env_and_flag() {
    let env = CliEnv::new();
    env.write_resource(
        "prompts/review.md",
        "---\ndescription: Review\n---\nReview $1 now.\n",
    );
    let output = Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(["-p", "/ext list --project"])
        .current_dir(&env.workspace)
        .env("HOME", &env.home)
        .env("LOOM_CONFIG_DIR", &env.config_dir)
        .env("LOOM_MODEL", "no-such-model")
        .env("LOOM_PROVIDER", "bogus-provider")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "no packages installed\n"
    );

    let output = env.run(&["-p", "/ext list --project", "--model", "no-such-model"]);
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // SubmitToModel template must validate the requested model instead of
    // running offline with CommandOnlyProvider.
    let output = env.run(&["-p", "/review src", "--model", "no-such-model"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
}

#[test]
fn binary_headless_probe_preserves_resumed_session_model_entries() {
    use loom_session::{EntryKind, FileSessionStore, SessionStore};

    let env = CliEnv::new();
    env.write_resource(
        "prompts/review.md",
        "---\ndescription: Review\n---\nReview $1 now.\n",
    );
    let sessions_dir = loom_coding_agent::config::workspace_layout_with_config_dir(
        &env.workspace,
        &env.config_dir,
    )
    .state_dir()
    .join("sessions");
    let store = FileSessionStore::new(&sessions_dir);
    let created = store.create().unwrap();
    let session_id = created.id.clone();
    store
        .append(
            &session_id,
            EntryKind::ModelChange {
                model: "claude-opus-4-6".to_string(),
                provider: Some("anthropic".to_string()),
            },
        )
        .unwrap();

    let model_changes = || -> Vec<(String, Option<String>)> {
        store
            .load(&session_id)
            .unwrap()
            .entries
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::ModelChange { model, provider } => Some((model, provider)),
                _ => None,
            })
            .collect()
    };
    let expected = vec![("claude-opus-4-6".to_string(), Some("anthropic".to_string()))];

    let display = env.run(&[
        "-p",
        "/ext list --project",
        "--session",
        &session_id,
        "--model",
        "no-such-model",
    ]);
    assert!(
        display.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&display.stdout),
        String::from_utf8_lossy(&display.stderr)
    );
    assert_eq!(model_changes(), expected);

    let submit = env.run(&[
        "-p",
        "/review src",
        "--session",
        &session_id,
        "--model",
        "no-such-model",
    ]);
    assert_eq!(submit.status.code(), Some(1));
    assert!(submit.stdout.is_empty());
    assert_eq!(model_changes(), expected);
}
