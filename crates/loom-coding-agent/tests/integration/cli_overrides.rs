use std::io::Write;
use std::process::{Command, Stdio};

use loom_coding_agent::config::{Config, build_catalog};
use loom_coding_agent::session::resolve_requested_model_with_env;
use loom_core::ErrorKind;

fn parse_toml(text: &str) -> Config {
    toml::from_str(text).expect("valid config TOML")
}

fn env<'a>(entries: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| {
        entries
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| (*value).to_string())
    }
}

const MODEL_CONFIG: &str = r#"
model = "config-model"
provider = "anthropic"
base_url = "https://config.invalid/v1"

[models.config-model]
provider = "anthropic"

[models.alt-model]
provider = "anthropic"
"#;

#[test]
fn explicit_model_ignores_only_loom_model_env() {
    let mut config = parse_toml(MODEL_CONFIG);
    let catalog = build_catalog(&config);
    let lookup = env(&[
        ("LOOM_MODEL", "env-model"),
        ("LOOM_PROVIDER", "openai"),
        ("LOOM_BASE_URL", "https://env.invalid/v1"),
    ]);
    let resolved =
        resolve_requested_model_with_env(&mut config, &catalog, Some("alt-model"), &lookup)
            .expect("explicit model resolves");
    assert_eq!(resolved.model, "alt-model");
    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.base_url.as_deref(), Some("https://env.invalid/v1"));
    assert_eq!(config.model.as_deref(), Some("alt-model"));
}

#[test]
fn explicit_model_without_provider_env_keeps_config_provider() {
    let mut config = parse_toml(MODEL_CONFIG);
    let catalog = build_catalog(&config);
    let lookup = env(&[("LOOM_MODEL", "env-model")]);
    let resolved =
        resolve_requested_model_with_env(&mut config, &catalog, Some("alt-model"), &lookup)
            .expect("explicit model resolves");
    assert_eq!(resolved.model, "alt-model");
    assert_eq!(resolved.provider, "anthropic");
    assert_eq!(
        resolved.base_url.as_deref(),
        Some("https://config.invalid/v1")
    );
}

#[test]
fn non_explicit_model_uses_full_env_precedence_even_for_uncatalogued_model() {
    let mut config = parse_toml(MODEL_CONFIG);
    let catalog = build_catalog(&config);
    assert!(catalog.get("custom").is_none());
    let lookup = env(&[
        ("LOOM_MODEL", "custom"),
        ("LOOM_PROVIDER", "openai"),
        ("LOOM_BASE_URL", "https://env.invalid/v1"),
    ]);
    let resolved = resolve_requested_model_with_env(&mut config, &catalog, None, &lookup)
        .expect("env model resolves");
    assert_eq!(resolved.model, "custom");
    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.base_url.as_deref(), Some("https://env.invalid/v1"));
    assert_eq!(config.model.as_deref(), Some("custom"));
}

#[test]
fn explicit_model_must_exist_in_catalog() {
    let mut config = parse_toml(MODEL_CONFIG);
    let catalog = build_catalog(&config);
    let lookup = env(&[("LOOM_PROVIDER", "openai")]);
    let error = resolve_requested_model_with_env(&mut config, &catalog, Some("missing"), &lookup)
        .expect_err("unknown model must fail");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("unknown model: missing"),
        "{}",
        error.message
    );
}

struct CliEnv {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    workspace: std::path::PathBuf,
}

impl CliEnv {
    fn new(user_config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let config_dir = home.join(".config").join("loom");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(config_dir.join("config.toml"), user_config).unwrap();
        Self {
            _dir: dir,
            home,
            config_dir,
            workspace,
        }
    }

    fn command(&self, args: &[&str], envs: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loom"));
        command
            .args(args)
            .current_dir(&self.workspace)
            .env("HOME", &self.home)
            .env("LOOM_CONFIG_DIR", &self.config_dir)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("LOOM_MODEL")
            .env_remove("LOOM_PROVIDER")
            .env_remove("LOOM_BASE_URL");
        for (key, value) in envs {
            command.env(key, value);
        }
        command
    }

    fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        self.command(args, envs).output().unwrap()
    }

    fn run_repl(&self, args: &[&str], input: &str, envs: &[(&str, &str)]) -> std::process::Output {
        let mut child = self
            .command(args, envs)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

const REPL_CONFIG: &str = r#"
model = "base-model"
provider = "anthropic"
permission_mode = "bypass"
trust_project = true

[models.base-model]
provider = "anthropic"

[models.alt-model]
provider = "anthropic"
"#;

#[test]
fn repl_applies_model_and_permission_mode_flags_and_env_provider() {
    let env = CliEnv::new(REPL_CONFIG);
    let output = env.run_repl(
        &[
            "--workspace",
            env.workspace.to_str().unwrap(),
            "--model",
            "alt-model",
            "--permission-mode",
            "accept-edits",
        ],
        "/model\n/mode\n/quit\n",
        &[
            ("OPENAI_API_KEY", "test-key"),
            ("LOOM_MODEL", "wrong-model"),
            ("LOOM_PROVIDER", "openai"),
        ],
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("model: alt-model (openai)"),
        "REPL ignored --model or LOOM_PROVIDER:\n{stdout}"
    );
    assert!(
        stdout.contains("permission mode: accept-edits"),
        "REPL ignored --permission-mode:\n{stdout}"
    );
}

#[test]
fn headless_uses_env_model_provider_and_base_url_without_catalog_model() {
    use std::io::Read;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break Some(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break None,
            }
        };
        let stream = stream?;
        // On macOS/BSD an accepted socket inherits non-blocking mode from the
        // listener; switch back to blocking so read_timeout applies cleanly.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 2048];
        let mut stream = stream;
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n")
                        && String::from_utf8_lossy(&request).contains("custom")
                    {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = stream.write_all(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
        Some(String::from_utf8_lossy(&request).into_owned())
    });

    let env = CliEnv::new("trust_project = true\n");
    let base_url = format!("http://{address}/v1");
    let output = env.run(
        &["-p", "hi", "--output-format", "json"],
        &[
            ("OPENAI_API_KEY", "dummy-key"),
            ("LOOM_MODEL", "custom"),
            ("LOOM_PROVIDER", "openai"),
            ("LOOM_BASE_URL", &base_url),
        ],
    );
    let request = server.join().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let request = request.unwrap_or_else(|| {
        panic!("provider never contacted LOOM_BASE_URL: stdout={stdout}\nstderr={stderr}")
    });
    assert!(
        request.starts_with("POST /v1/chat/completions"),
        "unexpected request line:\n{request}"
    );
    assert!(request.contains("\"model\":\"custom\""), "{request}");
}
