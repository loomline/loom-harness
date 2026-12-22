use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_timer::Delay;
use loom_core::{
    ErrorKind, ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolResult, parse_tool_args,
    schema_for,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

const MAX_OUTPUT_CHARS: usize = 30_000;
const COALESCE_WINDOW: Duration = Duration::from_millis(30);
const FLUSH_THRESHOLD_BYTES: usize = 16 * 1024;
const EXIT_IDLE_GRACE: Duration = Duration::from_millis(150);
const ABORT_DRAIN_GRACE: Duration = Duration::from_millis(100);
/// Upper bound for a configured timeout, mirroring common shell tool limits
/// and keeping `Instant` deadline arithmetic representable.
const MAX_TIMEOUT_SECS: u64 = 2_147_483;
const STDOUT_KIND: &str = "stdout_delta";
const STDERR_KIND: &str = "stderr_delta";

static NEXT_SPILL_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Deserialize, JsonSchema)]
struct BashArgs {
    #[schemars(description = "Shell command to run in the workspace root")]
    command: String,
    #[schemars(description = "Optional timeout in seconds")]
    timeout: Option<u64>,
}

pub struct BashTool {
    root: PathBuf,
}

impl BashTool {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

fn trim_trailing_newlines(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

fn resolve_shell() -> String {
    #[cfg(unix)]
    {
        if Path::new("/bin/bash").is_file() {
            return "/bin/bash".to_string();
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join("bash");
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
        }
    }
    "sh".to_string()
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    kind: u8,
    tx: mpsc::UnboundedSender<(u8, Vec<u8>)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send((kind, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

/// Ensures stdout/stderr reader tasks are aborted on exit or future drop, and
/// kills the entire process group if dropped before the direct shell exits.
struct ProcessGroupGuard {
    pid: Option<u32>,
    armed: bool,
    readers: Vec<tokio::task::JoinHandle<()>>,
}

impl ProcessGroupGuard {
    fn new(pid: Option<u32>, readers: Vec<tokio::task::JoinHandle<()>>) -> Self {
        Self {
            pid,
            armed: true,
            readers,
        }
    }

    fn disarm_kill(&mut self) {
        self.armed = false;
    }

    fn abort_readers(&mut self) {
        for handle in self.readers.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.abort_readers();
        if self.armed {
            kill_process_group(self.pid);
        }
    }
}

/// Incremental UTF-8 decoder for streamed tool output: bytes are decoded as
/// soon as a complete scalar value is available, while an incomplete trailing
/// multi-byte sequence stays buffered across coalescing flushes. Lossy
/// replacement is applied only when the stream ends.
struct Utf8Decoder {
    bytes: Vec<u8>,
    text: String,
}

impl Utf8Decoder {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            text: String::new(),
        }
    }

    fn push_decode(&mut self, chunk: &[u8]) -> String {
        self.bytes.extend_from_slice(chunk);
        self.decode_valid();
        self.take_text()
    }

    fn decode_valid(&mut self) {
        let mut consumed = 0usize;
        loop {
            if consumed >= self.bytes.len() {
                break;
            }
            match std::str::from_utf8(&self.bytes[consumed..]) {
                Ok(valid) => {
                    self.text.push_str(valid);
                    consumed = self.bytes.len();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid =
                            std::str::from_utf8(&self.bytes[consumed..consumed + valid_up_to])
                                .expect("valid_up_to prefix is valid UTF-8");
                        self.text.push_str(valid);
                    }
                    consumed += valid_up_to;
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.text.push('\u{FFFD}');
                            consumed += invalid_len;
                        }
                        None => break,
                    }
                }
            }
        }
        if consumed > 0 {
            self.bytes.drain(..consumed);
        }
    }

    fn finish_text(&mut self) -> String {
        self.decode_valid();
        if !self.bytes.is_empty() {
            self.text.push_str(&String::from_utf8_lossy(&self.bytes));
            self.bytes.clear();
        }
        self.take_text()
    }

    fn take_text(&mut self) -> String {
        std::mem::take(&mut self.text)
    }
}

/// Caps the total number of characters across all streaming updates so a huge
/// command cannot flood frontends even though the final result is bounded.
struct UpdateBudget {
    remaining_chars: usize,
}

impl UpdateBudget {
    fn new() -> Self {
        Self {
            remaining_chars: MAX_OUTPUT_CHARS,
        }
    }

    fn take(&mut self, pending: &mut String) -> String {
        if pending.is_empty() {
            return String::new();
        }
        let count = pending.chars().count();
        if count <= self.remaining_chars {
            self.remaining_chars -= count;
            return std::mem::take(pending);
        }
        if self.remaining_chars == 0 {
            pending.clear();
            return String::new();
        }
        let mut delta: String = pending.chars().take(self.remaining_chars).collect();
        self.remaining_chars = 0;
        delta.push_str("... (output truncated)");
        pending.clear();
        delta
    }
}

/// Bounded, arrival-ordered output buffer. Keeps the most recent
/// `MAX_OUTPUT_CHARS` characters in memory; once output exceeds the budget the
/// full stream is spilled to a temporary file so the notice can point at it.
struct OutputAccumulator {
    text: String,
    total_chars: usize,
    truncated: bool,
    full_path: Option<PathBuf>,
    spill: Option<std::fs::File>,
}

impl OutputAccumulator {
    fn new() -> Self {
        Self {
            text: String::new(),
            total_chars: 0,
            truncated: false,
            full_path: None,
            spill: None,
        }
    }

    fn push(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.total_chars = self.total_chars.saturating_add(chunk.chars().count());
        if self.truncated {
            self.write_spill(chunk);
            self.text.push_str(chunk);
            if self.text.len() > MAX_OUTPUT_CHARS * 4 {
                self.trim_tail_exact();
            }
        } else {
            self.text.push_str(chunk);
            if self.total_chars > MAX_OUTPUT_CHARS {
                self.begin_spill();
            }
        }
    }

    fn begin_spill(&mut self) {
        self.truncated = true;
        let path = std::env::temp_dir().join(format!(
            "loom-bash-{}-{}.txt",
            std::process::id(),
            NEXT_SPILL_ID.fetch_add(1, Ordering::Relaxed)
        ));
        if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(&path)
            && file.write_all(self.text.as_bytes()).is_ok()
        {
            self.full_path = Some(path);
            self.spill = Some(file);
        }
        self.trim_tail_exact();
    }

    fn write_spill(&mut self, chunk: &str) {
        if let Some(file) = self.spill.as_mut() {
            let _ = file.write_all(chunk.as_bytes());
        }
    }

    fn trim_tail_exact(&mut self) {
        let count = self.text.chars().count();
        if count <= MAX_OUTPUT_CHARS {
            return;
        }
        let drop_chars = count - MAX_OUTPUT_CHARS;
        if let Some((byte_idx, _)) = self.text.char_indices().nth(drop_chars) {
            self.text.drain(..byte_idx);
        }
    }

    fn render(&mut self) -> String {
        self.trim_tail_exact();
        let tail = trim_trailing_newlines(&self.text);
        if self.truncated {
            let marker = match &self.full_path {
                Some(path) => format!("... (output truncated; full output: {})", path.display()),
                None => "... (output truncated)".to_string(),
            };
            if tail.is_empty() {
                marker
            } else {
                format!("{marker}\n{tail}")
            }
        } else if tail.is_empty() {
            "(no output)".to_string()
        } else {
            tail.to_string()
        }
    }
}

/// Collects decoded output for both streams, keeps arrival order for the final
/// result, and emits coalesced streaming updates.
struct StreamCollector<'a> {
    ctx: &'a ToolContext,
    out_decoder: Utf8Decoder,
    err_decoder: Utf8Decoder,
    accumulator: OutputAccumulator,
    out_pending: String,
    err_pending: String,
    budget: UpdateBudget,
}

impl<'a> StreamCollector<'a> {
    fn new(ctx: &'a ToolContext) -> Self {
        Self {
            ctx,
            out_decoder: Utf8Decoder::new(),
            err_decoder: Utf8Decoder::new(),
            accumulator: OutputAccumulator::new(),
            out_pending: String::new(),
            err_pending: String::new(),
            budget: UpdateBudget::new(),
        }
    }

    fn push(&mut self, kind: u8, bytes: &[u8]) {
        let (decoder, pending) = if kind == 0 {
            (&mut self.out_decoder, &mut self.out_pending)
        } else {
            (&mut self.err_decoder, &mut self.err_pending)
        };
        let decoded = decoder.push_decode(bytes);
        if decoded.is_empty() {
            return;
        }
        self.accumulator.push(&decoded);
        pending.push_str(&decoded);
        if pending.len() >= FLUSH_THRESHOLD_BYTES {
            self.flush_kind(kind);
        }
    }

    fn flush_kind(&mut self, kind: u8) {
        let pending = if kind == 0 {
            &mut self.out_pending
        } else {
            &mut self.err_pending
        };
        let delta = self.budget.take(pending);
        if delta.is_empty() {
            return;
        }
        let name = if kind == 0 { STDOUT_KIND } else { STDERR_KIND };
        self.ctx
            .emit_update(serde_json::json!({"kind": name, "delta": delta}));
    }

    fn flush_pending(&mut self) {
        self.flush_kind(0);
        self.flush_kind(1);
    }

    fn finish_kind(&mut self, kind: u8) {
        let (decoder, pending) = if kind == 0 {
            (&mut self.out_decoder, &mut self.out_pending)
        } else {
            (&mut self.err_decoder, &mut self.err_pending)
        };
        let decoded = decoder.finish_text();
        if !decoded.is_empty() {
            self.accumulator.push(&decoded);
            pending.push_str(&decoded);
        }
        self.flush_kind(kind);
    }

    fn finish(&mut self) {
        self.finish_kind(0);
        self.finish_kind(1);
    }

    fn render(&mut self) -> String {
        self.accumulator.render()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortReason {
    Timeout,
    Cancelled,
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Negative pid signals the whole process group created with
        // `process_group(0)`, so descendants that keep pipes open die too.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

async fn terminate_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    kill_process_group(pid);
    let _ = child.start_kill();
    let _ = child.wait().await;
}

fn exit_code_detail(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("(exit code {})", 128 + signal);
        }
    }
    match status.code() {
        Some(code) => format!("(exit code {code})"),
        None => "(exit code unknown)".to_string(),
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Run a shell command in the workspace root and return its combined stdout and stderr."
    }

    fn parameters(&self) -> serde_json::Value {
        schema_for::<BashArgs>()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default().with_shell_command_arg("command")
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let args = match parse_tool_args::<BashArgs>(args) {
            Ok(args) => args,
            Err(err) => return err,
        };
        if let Some(timeout) = args.timeout {
            if timeout == 0 {
                return ToolResult::error_kind(
                    ErrorKind::InvalidRequest,
                    "timeout must be greater than 0 seconds",
                );
            }
            if timeout > MAX_TIMEOUT_SECS {
                return ToolResult::error_kind(
                    ErrorKind::InvalidRequest,
                    format!("timeout exceeds maximum of {MAX_TIMEOUT_SECS} seconds"),
                );
            }
        }
        if ctx.is_cancelled() {
            return ToolResult::error("command cancelled");
        }
        let shell = resolve_shell();
        let mut command = Command::new(&shell);
        command
            .arg("-c")
            .arg(&args.command)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => return ToolResult::error(format!("failed to run command: {err}")),
        };
        let pid = child.id();

        let (tx, mut rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
        let mut readers = Vec::with_capacity(2);
        if let Some(stdout) = child.stdout.take() {
            readers.push(spawn_reader(stdout, 0, tx.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(spawn_reader(stderr, 1, tx.clone()));
        }
        drop(tx);
        let mut guard = ProcessGroupGuard::new(pid, readers);

        let mut ticker = tokio::time::interval(COALESCE_WINDOW);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut collector = StreamCollector::new(&ctx);
        let mut readers_open = true;
        let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
        let mut abort: Option<AbortReason> = None;
        let mut idle_deadline: Option<tokio::time::Instant> = None;
        let timeout_secs = args.timeout;
        let timeout_fut = async {
            match timeout_secs {
                Some(secs) => Delay::new(Duration::from_secs(secs)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(timeout_fut);

        loop {
            if abort.is_some() || (!readers_open && exit.is_some()) {
                break;
            }
            tokio::select! {
                chunk = rx.recv(), if readers_open => match chunk {
                    Some((kind, bytes)) => {
                        if exit.is_some() {
                            // Bounded idle grace: background descendants may
                            // still be streaming briefly after the direct shell
                            // exits, but an idle pipe holder must not hang us.
                            idle_deadline = Some(tokio::time::Instant::now() + EXIT_IDLE_GRACE);
                        }
                        collector.push(kind, &bytes);
                    }
                    None => {
                        readers_open = false;
                        idle_deadline = None;
                        collector.finish();
                    }
                },
                status = child.wait(), if exit.is_none() => {
                    if status.is_ok() {
                        guard.disarm_kill();
                    }
                    exit = Some(status);
                    if readers_open {
                        idle_deadline = Some(tokio::time::Instant::now() + EXIT_IDLE_GRACE);
                    }
                }
                _ = tokio::time::sleep_until(idle_deadline.unwrap_or_else(tokio::time::Instant::now)), if idle_deadline.is_some() => {
                    while let Ok((kind, bytes)) = rx.try_recv() {
                        collector.push(kind, &bytes);
                    }
                    // Normal shell exit already disarmed process-group kill:
                    // abort readers and return promptly while leaving
                    // intentionally backgrounded descendants alive.
                    guard.abort_readers();
                    readers_open = false;
                    idle_deadline = None;
                    collector.finish();
                }
                _ = ticker.tick() => {
                    collector.flush_pending();
                }
                _ = &mut timeout_fut => {
                    abort = Some(AbortReason::Timeout);
                }
                _ = ctx.cancel.cancelled() => {
                    abort = Some(AbortReason::Cancelled);
                }
            }
        }

        if let Some(reason) = abort {
            terminate_child(&mut child, pid).await;
            guard.disarm_kill();
            let drain = async {
                while let Some((kind, bytes)) = rx.recv().await {
                    collector.push(kind, &bytes);
                }
            };
            let _ = tokio::time::timeout(ABORT_DRAIN_GRACE, drain).await;
            guard.abort_readers();
            collector.finish();
            let partial = collector.render();
            let header = match reason {
                AbortReason::Timeout => format!(
                    "command timed out after {}s",
                    timeout_secs.unwrap_or_default()
                ),
                AbortReason::Cancelled => "command cancelled".to_string(),
            };
            return if partial == "(no output)" {
                ToolResult::error(header)
            } else {
                ToolResult::error(format!("{header}\n{partial}"))
            };
        }

        guard.abort_readers();
        collector.finish();
        let status = match exit {
            Some(Ok(status)) => status,
            Some(Err(err)) => return ToolResult::error(format!("failed to run command: {err}")),
            None => return ToolResult::error("failed to run command: no exit status"),
        };
        let text = collector.render();
        if status.success() {
            ToolResult::text(text)
        } else {
            ToolResult::error(format!("{text}\n{}", exit_code_detail(&status)))
        }
    }
}
