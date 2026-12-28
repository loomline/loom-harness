//! Interactive `loom setup` CLI subcommand for first-run provider onboarding.
//!
//! Writes provider/model selection to `~/.loom/config.toml`, stores optional
//! manually-entered API keys in `~/.loom/credentials.toml` (`0600` on Unix),
//! and marks onboarding complete in `~/.loom/state.json`. Environment
//! variables are always detected and preferred over stored keys.

use std::io::{self, IsTerminal, Write};

use crate::config::{
    Config, CredentialSource, CredentialsFile, OnboardingProviderPreset, OnboardingState,
    ProbeOutcome, ProviderReadiness, apply_provider_selection_to_config, detect_provider_readiness,
    probe_provider_connection,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupCliError {
    Usage(String),
    Failed(String),
}

pub fn usage() -> &'static str {
    "usage: loom setup [--status]"
}

/// Run `loom setup`.
pub async fn run_setup(args: &[String]) -> Result<(), SetupCliError> {
    if args.len() == 1 && args[0] == "--status" {
        return print_status();
    }
    if args.len() == 1 && (args[0] == "-h" || args[0] == "--help") {
        println!("{}", usage());
        return Ok(());
    }
    if !args.is_empty() {
        return Err(SetupCliError::Usage(format!(
            "unexpected argument `{}`",
            args[0]
        )));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(SetupCliError::Failed(
            "interactive setup requires a TTY; set ANTHROPIC_API_KEY or OPENAI_API_KEY instead"
                .to_string(),
        ));
    }

    let config_path = Config::user_config_path()
        .ok_or_else(|| SetupCliError::Failed("could not locate user config directory".into()))?;
    let creds_path = CredentialsFile::default_path()
        .ok_or_else(|| SetupCliError::Failed("could not locate credentials path".into()))?;
    let state_path = OnboardingState::default_path()
        .ok_or_else(|| SetupCliError::Failed("could not locate onboarding state path".into()))?;

    println!("◆ loom setup — configure your model provider\n");
    for (idx, preset) in OnboardingProviderPreset::ALL.iter().enumerate() {
        let env_note = preset
            .env_var()
            .filter(|name| {
                std::env::var(name)
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
            })
            .map(|name| format!("  [detected {name}]"))
            .unwrap_or_default();
        println!("  {}. {}{}", idx + 1, preset.label(), env_note);
    }

    let choice = prompt_line("\nSelect provider [1-4] (default 1): ")?;
    let preset = match choice.trim() {
        "" | "1" => OnboardingProviderPreset::Anthropic,
        "2" => OnboardingProviderPreset::OpenAi,
        "3" => OnboardingProviderPreset::CustomOpenAi,
        "4" => OnboardingProviderPreset::Ollama,
        other => {
            return Err(SetupCliError::Failed(format!(
                "invalid selection `{other}`; expected 1-4"
            )));
        }
    };

    let base_url = match preset {
        OnboardingProviderPreset::CustomOpenAi => {
            let input = prompt_line("Base URL (e.g. https://api.deepseek.com/v1): ")?;
            let trimmed = input.trim();
            if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
                return Err(SetupCliError::Failed(
                    "base URL must start with http:// or https://".to_string(),
                ));
            }
            Some(trimmed.to_string())
        }
        OnboardingProviderPreset::Ollama => {
            let default_url = preset
                .default_base_url()
                .unwrap_or("http://localhost:11434/v1");
            let input = prompt_line(&format!("Base URL [{default_url}]: "))?;
            let trimmed = input.trim();
            if trimmed.is_empty() {
                Some(default_url.to_string())
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => {
            let input = prompt_line("Base URL override (optional, Enter for default): ")?;
            let trimmed = input.trim();
            if trimmed.is_empty() {
                None
            } else if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
                return Err(SetupCliError::Failed(
                    "base URL must start with http:// or https://".to_string(),
                ));
            } else {
                Some(trimmed.to_string())
            }
        }
    };

    let mut creds = CredentialsFile::load_from(&creds_path)
        .map_err(|error| SetupCliError::Failed(error.to_string()))?;
    let mut entered_key: Option<String> = None;
    let mut effective_key: Option<String> = None;
    if let Some(env_name) = preset.env_var() {
        let env_val = std::env::var(env_name)
            .ok()
            .filter(|v| !v.trim().is_empty());
        if let Some(val) = env_val {
            println!("Using API key from environment variable {env_name}.");
            effective_key = Some(val);
        } else {
            let prompt = if preset.requires_api_key() {
                format!(
                    "API key (stored in {} with 0600 perms): ",
                    creds_path.display()
                )
            } else {
                format!(
                    "API key (optional, Enter to skip; stored in {}): ",
                    creds_path.display()
                )
            };
            let key = prompt_secret(&prompt)?;
            let trimmed = key.trim().to_string();
            if !trimmed.is_empty() {
                entered_key = Some(trimmed.clone());
                effective_key = Some(trimmed);
            } else if preset.requires_api_key() {
                println!(
                    "No key entered; set {env_name} or run `loom setup` later before sending prompts."
                );
            }
        }
    }

    let default_model = preset.default_model();
    let model_input = prompt_line(&format!("Default model [{default_model}]: "))?;
    let model = if model_input.trim().is_empty() {
        default_model
    } else {
        model_input.trim()
    };
    let ctx_input =
        prompt_line("Context window override (tokens, optional; affects compaction): ")?;
    let context_window = if ctx_input.trim().is_empty() {
        None
    } else {
        let parsed = ctx_input.trim().parse::<usize>().map_err(|_| {
            SetupCliError::Failed("context window must be a positive integer".to_string())
        })?;
        if parsed == 0 {
            return Err(SetupCliError::Failed(
                "context window must be greater than zero".to_string(),
            ));
        }
        Some(parsed)
    };

    println!("\nChecking connection...");
    let probe =
        probe_provider_connection(preset, model, base_url.as_deref(), effective_key.as_deref())
            .await;
    println!("Connectivity check: {}", probe.summary());
    if !probe.is_ok() && !matches!(probe, ProbeOutcome::Skipped { .. }) {
        let confirm = prompt_line("Save configuration anyway? [y/N]: ")?;
        let trimmed = confirm.trim().to_ascii_lowercase();
        if trimmed != "y" && trimmed != "yes" {
            println!("Setup cancelled; no files were modified.");
            return Ok(());
        }
    }

    if let Some(key) = entered_key {
        creds.set_api_key(preset.slug(), key);
        creds
            .save_to(&creds_path)
            .map_err(|error| SetupCliError::Failed(error.to_string()))?;
    }

    apply_provider_selection_to_config(
        &config_path,
        preset,
        model,
        base_url.as_deref(),
        context_window,
    )
    .map_err(|error| SetupCliError::Failed(error.to_string()))?;

    let mut state = OnboardingState::load_from(&state_path)
        .map_err(|error| SetupCliError::Failed(error.to_string()))?;
    state.mark_onboarding_complete();
    state
        .save_to(&state_path)
        .map_err(|error| SetupCliError::Failed(error.to_string()))?;

    println!(
        "\nSaved provider `{}` (model `{model}`) to {}.",
        preset.slug(),
        config_path.display()
    );
    println!("Run `loom` to start the terminal UI.");
    Ok(())
}

fn print_status() -> Result<(), SetupCliError> {
    let config = Config::load_paths(None, Config::user_config_path().as_deref())
        .map_err(|error| SetupCliError::Failed(error.to_string()))?;
    let creds = CredentialsFile::default_path()
        .map(|path| CredentialsFile::load_from(&path))
        .transpose()
        .map_err(|error| SetupCliError::Failed(error.to_string()))?
        .unwrap_or_default();
    let state = OnboardingState::default_path()
        .map(|path| OnboardingState::load_from(&path))
        .transpose()
        .map_err(|error| SetupCliError::Failed(error.to_string()))?
        .unwrap_or_default();

    let readiness = detect_provider_readiness(&config, &|key| std::env::var(key).ok(), &creds);
    match readiness {
        ProviderReadiness::Ready { provider, source } => {
            let source_label = match source {
                CredentialSource::Env(name) => format!("env:{name}"),
                CredentialSource::CredentialsFile => "credentials.toml".to_string(),
                CredentialSource::LocalEndpoint => "local endpoint".to_string(),
            };
            println!("provider: ready ({provider}, via {source_label})");
        }
        ProviderReadiness::Missing => {
            println!("provider: missing (run `loom setup`)");
        }
    }
    println!(
        "onboarding: {}",
        if state.is_onboarding_complete() {
            "complete"
        } else {
            "pending"
        }
    );
    Ok(())
}

fn prompt_line(prompt: &str) -> Result<String, SetupCliError> {
    print!("{prompt}");
    io::stdout()
        .flush()
        .map_err(|error| SetupCliError::Failed(format!("failed to flush stdout: {error}")))?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|error| SetupCliError::Failed(format!("failed to read input: {error}")))?;
    Ok(line)
}

#[cfg(unix)]
fn prompt_secret(prompt: &str) -> Result<String, SetupCliError> {
    use std::os::unix::io::AsRawFd;

    print!("{prompt}");
    io::stdout()
        .flush()
        .map_err(|error| SetupCliError::Failed(format!("failed to flush stdout: {error}")))?;

    let fd = io::stdin().as_raw_fd();
    let mut old_termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is stdin's valid raw file descriptor and `old_termios` is writable.
    let saved = unsafe { libc::tcgetattr(fd, old_termios.as_mut_ptr()) } == 0;
    let old = if saved {
        // SAFETY: `tcgetattr` succeeded above.
        let orig = unsafe { old_termios.assume_init() };
        let mut hidden = orig;
        hidden.c_lflag &= !libc::ECHO;
        // SAFETY: applying modified termios copy to the same valid stdin fd.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) };
        Some(orig)
    } else {
        None
    };

    let mut line = String::new();
    let read_result = io::stdin().read_line(&mut line);
    if let Some(orig) = old {
        // SAFETY: restoring the exact termios state saved before disabling echo.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &orig) };
    }
    println!();
    read_result
        .map_err(|error| SetupCliError::Failed(format!("failed to read secret: {error}")))?;
    Ok(line)
}

#[cfg(not(unix))]
fn prompt_secret(prompt: &str) -> Result<String, SetupCliError> {
    prompt_line(prompt)
}
