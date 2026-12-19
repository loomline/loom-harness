//! Minimal alternate application built only on harness crates and the Rust
//! embedding facade. It does not import `loom_coding_agent::frontend` (no TUI,
//! REPL, or app-server frontend) and observes streamed turns through an
//! injected event sink.
//!
//! Usage:
//!   cargo run -p loom-embed --example alternate_app -- [--workspace DIR] [--config-dir DIR] [--offline] "prompt"
//! With no prompt argument the prompt is read from stdin. Without `--offline`
//! the coding-agent default provider is resolved from config and environment.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use loom_core::{
    AgentEndReason, AgentEvent, ContentBlock, ErrorKind, LoomError, Message, MessageDelta,
    ModelEvent, ModelProvider, ModelRequest, ModelStream, Role,
};
use loom_embed::{EmbeddingBuilder, SessionEventSink};

#[derive(Default)]
struct PrintSink {
    saw_delta: AtomicBool,
    in_line: AtomicBool,
}

impl PrintSink {
    fn line_open(&self) -> bool {
        self.in_line.swap(false, Ordering::SeqCst)
    }
}

impl SessionEventSink for PrintSink {
    fn on_event(&self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.saw_delta.store(false, Ordering::SeqCst);
            }
            AgentEvent::MessageUpdate {
                delta: MessageDelta::TextDelta { delta, .. },
            } => {
                print!("{delta}");
                let _ = std::io::stdout().flush();
                self.saw_delta.store(true, Ordering::SeqCst);
                self.in_line.store(true, Ordering::SeqCst);
            }
            AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
                if !self.saw_delta.swap(false, Ordering::SeqCst) {
                    let text: String = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                    self.in_line.store(true, Ordering::SeqCst);
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_name,
                arguments,
                ..
            } => {
                if self.line_open() {
                    println!();
                }
                println!("[tool start] {tool_name} {arguments}");
            }
            AgentEvent::ToolExecutionEnd {
                tool_name,
                is_error,
                ..
            } => {
                if self.line_open() {
                    println!();
                }
                println!(
                    "[tool end] {tool_name} {}",
                    if *is_error { "error" } else { "ok" }
                );
            }
            AgentEvent::AgentEnd { reason } => {
                if self.line_open() {
                    println!();
                }
                println!("[end: {reason:?}]");
            }
            _ => {}
        }
    }
}

struct OfflineProvider;

impl ModelProvider for OfflineProvider {
    fn name(&self) -> &str {
        "offline"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let prompt = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map(|message| {
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let text = format!("offline echo: {prompt}");
        let events = vec![
            ModelEvent::TextDelta {
                index: 0,
                delta: text.clone(),
            },
            ModelEvent::Message(Message::assistant_text(text)),
        ];
        Box::pin(futures::stream::iter(events))
    }
}

struct Options {
    workspace: PathBuf,
    config_dir: Option<PathBuf>,
    offline: bool,
    prompt: String,
}

fn parse_args() -> Result<Options, LoomError> {
    let mut workspace = None;
    let mut config_dir = None;
    let mut offline = false;
    let mut prompt_parts = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => {
                let value = args.next().ok_or_else(|| {
                    LoomError::new(ErrorKind::InvalidRequest, "--workspace requires a path")
                })?;
                workspace = Some(PathBuf::from(value));
            }
            "--config-dir" => {
                let value = args.next().ok_or_else(|| {
                    LoomError::new(ErrorKind::InvalidRequest, "--config-dir requires a path")
                })?;
                config_dir = Some(PathBuf::from(value));
            }
            "--offline" => offline = true,
            "--help" | "-h" => {
                println!(
                    "usage: alternate_app [--workspace DIR] [--config-dir DIR] [--offline] [prompt...]"
                );
                std::process::exit(0);
            }
            other => prompt_parts.push(other.to_string()),
        }
    }
    let workspace = match workspace {
        Some(workspace) => workspace,
        None => std::env::current_dir().map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("cannot determine working directory: {error}"),
            )
        })?,
    };
    let prompt = if prompt_parts.is_empty() {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .map_err(|error| {
                LoomError::new(ErrorKind::Internal, format!("cannot read stdin: {error}"))
            })?;
        buffer.trim().to_string()
    } else {
        prompt_parts.join(" ")
    };
    if prompt.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "prompt argument or stdin text is required",
        ));
    }
    Ok(Options {
        workspace,
        config_dir,
        offline,
        prompt,
    })
}

async fn run() -> Result<(), LoomError> {
    let options = parse_args()?;
    let mut builder =
        EmbeddingBuilder::new(&options.workspace).with_event_sink(Arc::new(PrintSink::default()));
    if let Some(config_dir) = options.config_dir {
        builder = builder.with_config_dir(config_dir);
    }
    if options.offline {
        builder = builder.with_provider(Arc::new(OfflineProvider));
    }
    let mut session = builder.build_session()?;
    let reason = session.run_prompt(options.prompt).await?;
    if reason != AgentEndReason::Completed {
        return Err(LoomError::new(
            ErrorKind::Internal,
            format!("turn ended with {reason:?}"),
        ));
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("alternate_app: {error}");
        std::process::exit(1);
    }
}
