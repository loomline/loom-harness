//! Replaceable shell execution backend for [`crate::BashTool`].

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_timer::Delay;
use loom_core::CancellationToken;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

pub const MAX_OUTPUT_CHARS: usize = 30_000;
const OUTPUT_CHANNEL_CAPACITY: usize = 64;
const MAX_SPILL_BYTES: u64 = 64 * 1024 * 1024;
const COALESCE_WINDOW: Duration = Duration::from_millis(30);
const FLUSH_THRESHOLD_BYTES: usize = 16 * 1024;
const EXIT_IDLE_GRACE: Duration = Duration::from_millis(150);
const ABORT_DRAIN_GRACE: Duration = Duration::from_millis(100);
const STDOUT_KIND: &str = "stdout_delta";
const STDERR_KIND: &str = "stderr_delta";

static NEXT_SPILL_ID: AtomicU64 = AtomicU64::new(0);

/// Stream kind emitted by a [`ShellBackend`] while a command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellStream {
    Stdout,
    Stderr,
}

impl ShellStream {
    pub fn event_kind(self) -> &'static str {
        match self {
            Self::Stdout => STDOUT_KIND,
            Self::Stderr => STDERR_KIND,
        }
    }
}

/// Callback sink invoked by a [`ShellBackend`] for incremental output deltas.
pub type ShellOutputSink<'a> = &'a mut (dyn FnMut(ShellStream, &str) + Send);

/// Parameters passed to [`ShellBackend::exec`].
#[derive(Debug, Clone)]
pub struct ShellExecRequest {
    pub command: String,
    pub workdir: PathBuf,
    pub timeout: Option<Duration>,
}

/// Outcome returned by [`ShellBackend::exec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellExecOutput {
    Exited {
        output: String,
        exit_code: Option<i32>,
        signal: Option<i32>,
    },
    TimedOut {
        partial_output: String,
        timeout: Duration,
    },
    Cancelled {
        partial_output: String,
    },
}

/// Host-replaceable backend executing shell commands for [`crate::BashTool`].
#[async_trait]
pub trait ShellBackend: Send + Sync {
    async fn exec(
        &self,
        request: ShellExecRequest,
        cancel: CancellationToken,
        on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String>;
}

/// Default local shell backend using `/bin/bash` (fallback `sh`) with Unix
/// process-group isolation, 30ms output coalescing, and temp-file spilling.
#[derive(Debug, Default)]
pub struct LocalShellBackend;

impl LocalShellBackend {
    pub fn new() -> Self {
        Self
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
    tx: mpsc::Sender<(u8, Vec<u8>)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send((kind, buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

fn run_blocking_io<F: FnOnce()>(f: F) {
    if let Ok(handle) = tokio::runtime::Handle::try_current()
        && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(f);
    } else {
        f();
    }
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

struct OutputAccumulator {
    text: String,
    total_chars: usize,
    truncated: bool,
    full_path: Option<PathBuf>,
    spill: Option<std::fs::File>,
    spill_bytes: u64,
    spill_capped: bool,
    max_spill_bytes: u64,
}

impl OutputAccumulator {
    fn new() -> Self {
        Self::with_spill_cap(MAX_SPILL_BYTES)
    }

    fn with_spill_cap(max_spill_bytes: u64) -> Self {
        Self {
            text: String::new(),
            total_chars: 0,
            truncated: false,
            full_path: None,
            spill: None,
            spill_bytes: 0,
            spill_capped: false,
            max_spill_bytes,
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
            "shell-output-{}-{}.txt",
            std::process::id(),
            NEXT_SPILL_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let initial = self.text.as_bytes();
        let cap = self.max_spill_bytes;
        let mut written = 0u64;
        let mut capped = false;
        let mut opened: Option<std::fs::File> = None;
        run_blocking_io(|| {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            if let Ok(mut file) = opts.open(&path) {
                let to_write = (initial.len() as u64).min(cap) as usize;
                if file.write_all(&initial[..to_write]).is_ok() {
                    written = to_write as u64;
                    capped = to_write < initial.len() || written >= cap;
                    opened = Some(file);
                }
            }
        });
        if let Some(file) = opened {
            self.full_path = Some(path);
            self.spill = Some(file);
            self.spill_bytes = written;
            self.spill_capped = capped;
        }
        self.trim_tail_exact();
    }

    fn write_spill(&mut self, chunk: &str) {
        if self.spill_capped || self.spill.is_none() {
            return;
        }
        let remaining = self.max_spill_bytes.saturating_sub(self.spill_bytes);
        if remaining == 0 {
            self.spill_capped = true;
            return;
        }
        let bytes = chunk.as_bytes();
        let to_write = (bytes.len() as u64).min(remaining) as usize;
        let file = self.spill.as_mut().expect("checked is_some above");
        let mut ok = false;
        run_blocking_io(|| {
            ok = file.write_all(&bytes[..to_write]).is_ok();
        });
        if ok {
            self.spill_bytes = self.spill_bytes.saturating_add(to_write as u64);
            if to_write < bytes.len() || self.spill_bytes >= self.max_spill_bytes {
                self.spill_capped = true;
            }
        } else {
            self.spill_capped = true;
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
                Some(path) if self.spill_capped => format!(
                    "... (output truncated; spill capped at {} bytes: {})",
                    self.max_spill_bytes,
                    path.display()
                ),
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

struct StreamCollector<'a> {
    on_output: ShellOutputSink<'a>,
    out_decoder: Utf8Decoder,
    err_decoder: Utf8Decoder,
    accumulator: OutputAccumulator,
    out_pending: String,
    err_pending: String,
    budget: UpdateBudget,
}

impl<'a> StreamCollector<'a> {
    fn new(on_output: ShellOutputSink<'a>) -> Self {
        Self {
            on_output,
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
        let stream = if kind == 0 {
            ShellStream::Stdout
        } else {
            ShellStream::Stderr
        };
        (self.on_output)(stream, &delta);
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

fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

#[async_trait]
impl ShellBackend for LocalShellBackend {
    async fn exec(
        &self,
        request: ShellExecRequest,
        cancel: CancellationToken,
        on_output: ShellOutputSink<'_>,
    ) -> Result<ShellExecOutput, String> {
        if cancel.is_cancelled() {
            return Ok(ShellExecOutput::Cancelled {
                partial_output: String::new(),
            });
        }
        let workdir = request.workdir.clone();
        tokio::task::spawn_blocking(move || {
            let metadata = std::fs::metadata(&workdir)
                .map_err(|err| format!("invalid workdir `{}`: {err}", workdir.display()))?;
            if !metadata.is_dir() {
                return Err(format!(
                    "invalid workdir `{}`: not a directory",
                    workdir.display()
                ));
            }
            Ok(())
        })
        .await
        .map_err(|err| format!("failed to validate workdir: {err}"))??;
        let shell = resolve_shell();
        let mut command = Command::new(&shell);
        command
            .arg("-c")
            .arg(&request.command)
            .current_dir(&request.workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|err| format!("failed to run command: {err}"))?;
        let pid = child.id();

        let (tx, mut rx) = mpsc::channel::<(u8, Vec<u8>)>(OUTPUT_CHANNEL_CAPACITY);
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
        let mut collector = StreamCollector::new(on_output);
        let mut readers_open = true;
        let mut exit: Option<std::io::Result<std::process::ExitStatus>> = None;
        let mut abort: Option<AbortReason> = None;
        let mut idle_deadline: Option<tokio::time::Instant> = None;
        let timeout = request.timeout;
        let timeout_fut = async {
            match timeout {
                Some(duration) => Delay::new(duration).await,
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
                _ = cancel.cancelled() => {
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
            return Ok(match reason {
                AbortReason::Timeout => ShellExecOutput::TimedOut {
                    partial_output: partial,
                    timeout: timeout.unwrap_or_default(),
                },
                AbortReason::Cancelled => ShellExecOutput::Cancelled {
                    partial_output: partial,
                },
            });
        }

        guard.abort_readers();
        collector.finish();
        let status = match exit {
            Some(Ok(status)) => status,
            Some(Err(err)) => return Err(format!("failed to run command: {err}")),
            None => return Err("failed to run command: no exit status".to_string()),
        };
        let output = collector.render();
        Ok(ShellExecOutput::Exited {
            output,
            exit_code: status.code(),
            signal: exit_signal(&status),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_accumulator_enforces_spill_byte_cap() {
        let cap = (MAX_OUTPUT_CHARS + 512) as u64;
        let mut acc = OutputAccumulator::with_spill_cap(cap);
        let initial = "a".repeat(MAX_OUTPUT_CHARS + 100);
        acc.push(&initial);
        let extra = "b".repeat(4096);
        acc.push(&extra);
        let rendered = acc.render();
        let path = acc.full_path.expect("spill file must be created");
        let meta = std::fs::metadata(&path).expect("spill file must exist");
        let _ = std::fs::remove_file(&path);
        assert_eq!(meta.len(), cap, "spill file must stop at configured cap");
        assert!(
            rendered.contains("spill capped at"),
            "rendered marker must note spill cap: {rendered}"
        );
    }
}
