//! Bounded async stdio framing, stderr draining, and process-group setup for
//! [`RpcAsyncTransport`](crate::adapter::transport::RpcAsyncTransport).

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout, Command};

use crate::process::append_capped;

const STDERR_READ_BUF_BYTES: usize = 8 * 1024;

/// Reads one newline-delimited JSON frame into `buffer`, failing closed if the
/// line exceeds `max_bytes` without buffering unboundedly.
pub(crate) async fn read_bounded_json_line<'a>(
    reader: &mut BufReader<ChildStdout>,
    buffer: &'a mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<&'a [u8]>, LoomError> {
    buffer.clear();
    let cap = max_bytes.max(1);
    loop {
        let available = reader.fill_buf().await.map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("failed to read extension process output: {error}"),
            )
            .with_phase(ErrorPhase::Transport)
        })?;
        if available.is_empty() {
            return if buffer.is_empty() {
                Ok(None)
            } else {
                Ok(Some(buffer.as_slice()))
            };
        }
        match available.iter().position(|byte| *byte == b'\n') {
            Some(pos) => {
                if buffer.len() + pos > cap {
                    return Err(LoomError::new(
                        ErrorKind::Upstream,
                        format!("JSON-RPC message exceeds maximum size of {cap} bytes"),
                    )
                    .with_phase(ErrorPhase::Protocol));
                }
                buffer.extend_from_slice(&available[..pos]);
                reader.consume(pos + 1);
                return Ok(Some(buffer.as_slice()));
            }
            None => {
                if buffer.len() + available.len() > cap {
                    return Err(LoomError::new(
                        ErrorKind::Upstream,
                        format!("JSON-RPC message exceeds maximum size of {cap} bytes"),
                    )
                    .with_phase(ErrorPhase::Protocol));
                }
                buffer.extend_from_slice(available);
                let len = available.len();
                reader.consume(len);
            }
        }
    }
}

/// Drains plugin stderr asynchronously, capping each buffered line at
/// `max_line_bytes` and discarding overflow bytes until `\n` or EOF.
pub(crate) async fn stderr_loop(stderr: ChildStderr, extension_id: String, max_line_bytes: usize) {
    let mut reader = BufReader::with_capacity(STDERR_READ_BUF_BYTES, stderr);
    let cap = max_line_bytes.max(1);
    let mut buffer = Vec::with_capacity(cap.min(STDERR_READ_BUF_BYTES));
    let mut truncated = false;
    let mut saw_any = false;
    while let Ok(available) = reader.fill_buf().await {
        if available.is_empty() {
            if saw_any {
                log_stderr_line(&extension_id, &buffer, truncated);
            }
            break;
        }
        saw_any = true;
        if let Some(pos) = available.iter().position(|byte| *byte == b'\n') {
            let chunk = &available[..pos];
            append_capped(&mut buffer, chunk, cap, &mut truncated);
            reader.consume(pos + 1);
            log_stderr_line(&extension_id, &buffer, truncated);
            buffer.clear();
            truncated = false;
            saw_any = false;
        } else {
            append_capped(&mut buffer, available, cap, &mut truncated);
            let len = available.len();
            reader.consume(len);
        }
    }
}

fn log_stderr_line(extension_id: &str, buffer: &[u8], truncated: bool) {
    let text = String::from_utf8_lossy(buffer);
    tracing::debug!(
        target: "loom_ext_rpc",
        extension = %extension_id,
        truncated,
        stderr = %text.trim_end(),
        "extension stderr"
    );
}

#[cfg(unix)]
pub(crate) fn configure_tokio_process_group(command: &mut Command) {
    // SAFETY: setpgid(0, 0) is async-signal-safe and isolates the child and all
    // descendants in a dedicated process group for leak-free shutdown.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn configure_tokio_process_group(_command: &mut Command) {}

/// Strips caller-supplied `depth` and `parent_call_id` fields from
/// `nested_tool.execute` parameters and stamps the host-verified parent call
/// id when one is active.
pub(crate) fn sanitize_nested_tool_params(
    params: &mut serde_json::Value,
    active_call_id: Option<&str>,
) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    map.remove("depth");
    map.remove("parent_call_id");
    let opts = map
        .entry("options".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if !opts.is_object() {
        *opts = serde_json::Value::Object(serde_json::Map::new());
    }
    if let Some(opts_map) = opts.as_object_mut() {
        opts_map.remove("depth");
        opts_map.remove("parent_call_id");
        if let Some(parent_id) = active_call_id {
            opts_map.insert(
                "parent_call_id".to_string(),
                serde_json::Value::String(parent_id.to_string()),
            );
        }
    }
}
