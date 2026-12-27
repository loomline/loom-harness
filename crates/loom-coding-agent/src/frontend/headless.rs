use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{SystemTime, UNIX_EPOCH};

use loom_app_server::translate::Translator;
use loom_core::{AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Role};
use loom_protocol::SessionEventParams;
use loom_protocol::results::CommandOutputAction;
use uuid::Uuid;

use crate::session::CodingSession;

/// Output format for one headless turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
}

impl OutputFormat {
    /// Parse a CLI output format name.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "unknown output format `{other}`; expected `text` or `json`"
            )),
        }
    }
}

impl std::str::FromStr for OutputFormat {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Result of one headless turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessOutcome {
    pub end_reason: AgentEndReason,
    pub final_text: String,
    pub session_id: String,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn assistant_text(message: &loom_core::Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_error(error: impl std::fmt::Display) -> LoomError {
    LoomError::new(
        loom_core::ErrorKind::Internal,
        format!("failed to write headless output: {error}"),
    )
}

pub(crate) fn parse_slash_command(prompt: &str) -> Option<(&str, &str)> {
    let trimmed = prompt.trim();
    let without_slash = trimmed.strip_prefix('/')?;
    let (name, args) = match without_slash.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, rest.trim()),
        None => (without_slash, ""),
    };
    Some((name, args))
}

/// Run one headless turn and write its result to `out`.
///
/// A prompt beginning with `/` runs the session command path first:
/// `Display` commands (such as `/ext list`, `/mcp`, and display extension
/// commands) print their output and exit without a model request.
/// `SubmitToModel` commands (skills, prompt templates, `/init`, and
/// `SubmitToModel` extension commands) expand and then run a model turn (empty
/// `SubmitToModel` output completes without a model request).
/// `Silent` commands execute their side effects and emit no output.
/// In text mode display command output is written raw (plus a trailing
/// newline); in json mode one line
/// `{"type":"command_result","name":"...","output":"..."}` is emitted.
///
/// Otherwise in text mode only the final assistant text (plus a newline) is
/// written after the turn completes. In json mode every translated protocol
/// event is written as one compact `SessionEventParams` JSON line and flushed
/// immediately. Approvals fail closed because no interactive broker is
/// installed.
pub async fn run_headless(
    session: &mut CodingSession,
    prompt: &str,
    format: OutputFormat,
    out: &mut impl Write,
) -> Result<HeadlessOutcome, LoomError> {
    let session_id = session.session_id().to_string();
    let turn_prompt = if let Some((name, args)) = parse_slash_command(prompt) {
        let outcome = session.run_command_outcome(name, args).await?;
        match outcome.output_action {
            CommandOutputAction::SubmitToModel => {
                if outcome.output.trim().is_empty() {
                    return Ok(HeadlessOutcome {
                        end_reason: AgentEndReason::Completed,
                        final_text: String::new(),
                        session_id,
                    });
                }
                outcome.output
            }
            CommandOutputAction::Silent => {
                return Ok(HeadlessOutcome {
                    end_reason: AgentEndReason::Completed,
                    final_text: String::new(),
                    session_id,
                });
            }
            CommandOutputAction::Display | _ => {
                let output = outcome.output;
                match format {
                    OutputFormat::Text => {
                        out.write_all(output.as_bytes()).map_err(write_error)?;
                        if !output.ends_with('\n') {
                            out.write_all(b"\n").map_err(write_error)?;
                        }
                        out.flush().map_err(write_error)?;
                    }
                    OutputFormat::Json => {
                        let line = serde_json::json!({
                            "type": "command_result",
                            "name": name,
                            "output": output,
                        })
                        .to_string();
                        out.write_all(line.as_bytes())
                            .and_then(|()| out.write_all(b"\n"))
                            .and_then(|()| out.flush())
                            .map_err(write_error)?;
                    }
                }
                return Ok(HeadlessOutcome {
                    end_reason: AgentEndReason::Completed,
                    final_text: output,
                    session_id,
                });
            }
        }
    } else {
        prompt.to_string()
    };
    let index = Arc::new(AtomicUsize::new(0));
    let turn_id = Uuid::new_v4().simple().to_string();
    let mut translator = Translator::new(turn_id, index);
    let mut seq: u64 = 0;
    let mut final_text = String::new();
    let mut runtime_error: Option<LoomError> = None;
    let mut write_failure: Option<LoomError> = None;
    let cancel = CancellationToken::new();
    let cancel_on_write_error = cancel.clone();

    let result = {
        let mut on_event = |event: &AgentEvent| {
            if let AgentEvent::Error { error } = event {
                runtime_error.get_or_insert_with(|| error.clone());
            }
            if let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                // The last assistant message determines headless output even
                // when it carries no text (for example a thinking-only reply).
                final_text = assistant_text(message);
            }
            if format != OutputFormat::Json || write_failure.is_some() {
                return;
            }
            for protocol_event in translator.translate(event) {
                if !protocol_event.is_transient() {
                    seq += 1;
                }
                let (execution, frame) = loom_app_server::ownership::event_correlation(
                    &session_id,
                    None,
                    &protocol_event,
                );
                let params = SessionEventParams {
                    session_id: session_id.clone(),
                    log_epoch: 1,
                    seq,
                    event_id: Uuid::new_v4().simple().to_string(),
                    timestamp: now_unix_ms(),
                    execution: Some(execution),
                    frame: Some(frame),
                    event: protocol_event,
                };
                let line = match serde_json::to_string(&params) {
                    Ok(line) => line,
                    Err(error) => {
                        write_failure = Some(write_error(error));
                        cancel_on_write_error.cancel();
                        return;
                    }
                };
                if let Err(error) = out
                    .write_all(line.as_bytes())
                    .and_then(|()| out.write_all(b"\n"))
                    .and_then(|()| out.flush())
                {
                    write_failure = Some(write_error(error));
                    cancel_on_write_error.cancel();
                    return;
                }
            }
        };
        session.run_turn(turn_prompt, cancel, &mut on_event).await
    };
    let end_reason = result?;
    if let Some(error) = write_failure {
        return Err(error);
    }
    if format == OutputFormat::Text && end_reason == AgentEndReason::Error {
        // Print mode surfaces failures on stderr via the CLI error path and
        // keeps stdout empty instead of returning empty output silently.
        return Err(runtime_error.unwrap_or_else(|| {
            LoomError::new(
                loom_core::ErrorKind::Internal,
                "headless run ended with an error",
            )
        }));
    }
    if format == OutputFormat::Text && !final_text.is_empty() {
        out.write_all(final_text.as_bytes())
            .and_then(|()| out.write_all(b"\n"))
            .and_then(|()| out.flush())
            .map_err(write_error)?;
    }
    Ok(HeadlessOutcome {
        end_reason,
        final_text,
        session_id,
    })
}
