//! Minimal alternate application built only on harness crates and the Rust
//! embedding facade. It supplies its own runtime config, hooks and tool,
//! workspace state directory name, and event sink; it does not depend on the
//! reference CLI crate.
//!
//! Usage:
//!   cargo run -p loom-embed --example alternate_app -- --state-dir NAME [--workspace DIR] [--config-dir DIR] [--model MODEL] [--permission-mode MODE] [--no-extensions] [--offline] "prompt"
//! `--state-dir` is required: the facade has no default state directory name.
//! With no prompt argument the prompt is read from stdin. Without `--offline`
//! the configured model resolves a provider from the runtime catalog and the
//! injected/default API key store.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, ContentBlock, ErrorKind, LoomError, Message, MessageDelta,
    ModelEvent, ModelProvider, ModelRequest, ModelStream, Role, Tool, ToolContext, ToolResult,
};
use loom_embed::{EmbeddingBuilder, RuntimeConfig, RuntimeHooks, SessionEventSink, WorkspaceInfo};
use serde_json::json;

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

struct HostInfoTool {
    workspace: PathBuf,
}

#[async_trait]
impl Tool for HostInfoTool {
    fn name(&self) -> &str {
        "host_info"
    }

    fn description(&self) -> &str {
        "Return the workspace path and active host name"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!(
            "alternate_app workspace={}",
            self.workspace.display()
        ))
    }
}

struct Options {
    workspace: PathBuf,
    config_dir: Option<PathBuf>,
    state_dir: String,
    model: String,
    permission_mode: Option<String>,
    no_extensions: bool,
    offline: bool,
    prompt: String,
}

fn parse_args() -> Result<Options, LoomError> {
    let mut workspace = None;
    let mut config_dir = None;
    let mut state_dir = None;
    let mut model = "claude-sonnet-4-5".to_string();
    let mut permission_mode = None;
    let mut no_extensions = false;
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
            "--state-dir" => {
                state_dir = Some(args.next().ok_or_else(|| {
                    LoomError::new(ErrorKind::InvalidRequest, "--state-dir requires a name")
                })?);
            }
            "--model" => {
                model = args.next().ok_or_else(|| {
                    LoomError::new(ErrorKind::InvalidRequest, "--model requires a model id")
                })?;
            }
            "--permission-mode" => {
                permission_mode = Some(args.next().ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::InvalidRequest,
                        "--permission-mode requires a mode name",
                    )
                })?);
            }
            "--no-extensions" => no_extensions = true,
            "--offline" => offline = true,
            "--help" | "-h" => {
                println!(
                    "usage: alternate_app --state-dir NAME [--workspace DIR] [--config-dir DIR] [--model MODEL] [--permission-mode MODE] [--no-extensions] [--offline] [prompt...]"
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
    let state_dir = state_dir.ok_or_else(|| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            "--state-dir NAME is required; the embedding facade has no default state directory",
        )
    })?;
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
        state_dir,
        model,
        permission_mode,
        no_extensions,
        offline,
        prompt,
    })
}

async fn run() -> Result<(), LoomError> {
    let options = parse_args()?;
    let config = RuntimeConfig {
        model: Some(options.model.clone()),
        permission_mode: options.permission_mode.clone(),
        ..RuntimeConfig::default()
    };
    let hooks = RuntimeHooks::default()
        .with_tool(Arc::new(HostInfoTool {
            workspace: options.workspace.clone(),
        }))
        .with_prompt_parts(loom_runtime::PromptParts::new().with_role(
            loom_core::PromptSection::new(
                "role",
                "Role",
                "You are a concise assistant hosted by the alternate_app example.",
            ),
        ));
    let mut builder = EmbeddingBuilder::new(&options.workspace)
        .with_config(config)
        .with_state_dir_name(options.state_dir)
        .with_hooks(hooks)
        .with_custom_permission_modes(["review_only"])
        .with_workspace_info(WorkspaceInfo {
            root: options.workspace.display().to_string(),
            name: Some("alternate-app".to_string()),
        })
        .with_event_sink(Arc::new(PrintSink::default()));
    if options.no_extensions {
        builder = builder.without_extensions();
    } else {
        #[cfg(feature = "extensions")]
        {
            let composite = Arc::new(loom_embed::CompositeExtensionHost::builder().build());
            builder = builder.with_composite_host(composite);
        }
    }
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
