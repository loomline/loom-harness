//! `loom-acp` binary: serve ACP over stdio backed by a loom `--app-server`
//! child process.

use std::process::ExitCode;
use std::sync::Arc;

use loom_acp::{AppClientBackend, serve_acp};
use tokio::process::Command;

const USAGE: &str = "\
loom-acp: Agent Client Protocol adapter for loom

USAGE:
    loom-acp --app-server-cmd <COMMAND>

OPTIONS:
    --app-server-cmd <COMMAND>  Shell command that runs a loom app-server over stdio
    --help                      Show this help
    --version                   Show the adapter version

ACP itself is served over stdin/stdout as newline-delimited JSON-RPC 2.0.
";

enum Parsed {
    Help,
    Version,
    Run { command: String },
    Error(String),
}

fn parse_args<I>(args: I) -> Parsed
where
    I: IntoIterator<Item = String>,
{
    let mut command: Option<String> = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Parsed::Help,
            "--version" | "-V" => return Parsed::Version,
            "--app-server-cmd" => match iter.next() {
                Some(value) if !value.trim().is_empty() => command = Some(value),
                _ => return Parsed::Error("--app-server-cmd requires a command".to_string()),
            },
            _ => {
                if let Some(value) = arg.strip_prefix("--app-server-cmd=") {
                    if value.trim().is_empty() {
                        return Parsed::Error("--app-server-cmd requires a command".to_string());
                    }
                    command = Some(value.to_string());
                } else {
                    return Parsed::Error(format!("unknown argument: {arg}"));
                }
            }
        }
    }
    match command {
        Some(command) => Parsed::Run { command },
        None => Parsed::Error("missing required --app-server-cmd".to_string()),
    }
}

fn child_command(shell_command: &str) -> Command {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd");
        command.arg("/C").arg(shell_command);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.arg("-c").arg(shell_command);
        command
    };
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    command
}

async fn run(shell_command: String) -> Result<(), String> {
    let mut child = child_command(&shell_command)
        .spawn()
        .map_err(|error| format!("failed to spawn app-server command: {error}"))?;
    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "app-server child has no stdin".to_string())?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "app-server child has no stdout".to_string())?;
    let backend = match AppClientBackend::connect(child_stdout, child_stdin).await {
        Ok(backend) => backend,
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(format!("failed to connect to app-server: {error}"));
        }
    };
    let result = serve_acp(tokio::io::stdin(), tokio::io::stdout(), Arc::new(backend))
        .await
        .map_err(|error| format!("ACP server error: {error}"));
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = std::env::args().skip(1);
    match parse_args(args) {
        Parsed::Help => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Parsed::Version => {
            println!("loom-acp {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Parsed::Error(message) => {
            eprintln!("loom-acp: {message}\n\n{USAGE}");
            ExitCode::from(2)
        }
        Parsed::Run { command } => match run(command).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("loom-acp: {message}");
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_app_server_command_forms() {
        assert!(matches!(
            parse_args(["--app-server-cmd".to_string(), "loom --app-server".to_string()]),
            Parsed::Run { command } if command == "loom --app-server"
        ));
        assert!(matches!(
            parse_args(["--app-server-cmd=loom --app-server".to_string()]),
            Parsed::Run { command } if command == "loom --app-server"
        ));
        assert!(matches!(
            parse_args(["--app-server-cmd".to_string()]),
            Parsed::Error(_)
        ));
        assert!(matches!(parse_args(Vec::<String>::new()), Parsed::Error(_)));
        assert!(matches!(parse_args(["--help".to_string()]), Parsed::Help));
        assert!(matches!(
            parse_args(["--version".to_string()]),
            Parsed::Version
        ));
        assert!(matches!(
            parse_args(["--bogus".to_string()]),
            Parsed::Error(_)
        ));
    }
}
